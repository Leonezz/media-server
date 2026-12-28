// The three synthetic tracks carry distinct tones. Force complete sample
// durations for MP3, AC-3 and the primary E-AC-3 programme so that
// encoder delay edits cannot alter this access-unit fixture.
// ffmpeg -v error -nostdin \
//  -f lavfi -i 'aevalsrc=0.16*sin(2*PI*750*t)|0.22*sin(2*PI*1500*t):s=48000:d=0.384:c=stereo' \
//  -f lavfi -i 'aevalsrc=0.1*sin(2*PI*375*t)|0.12*sin(2*PI*750*t)|0.14*sin(2*PI*1125*t)|0.16*sin(2*PI*62.5*t)|0.18*sin(2*PI*1500*t)|0.2*sin(2*PI*1875*t):s=48000:d=0.384:c=5.1(side)' \
//  -f lavfi -i 'sine=frequency=250:sample_rate=48000:duration=0.384' \
//  -map 0:a -map 1:a -map 2:a -c:a:0 libmp3lame -b:a:0 96k -c:a:1 ac3 -b:a:1 320k -c:a:2 eac3 -b:a:2 64k \
//  -bsf:a:0 'setts=pts=N*1152:dts=N*1152:duration=1152' \
//  -bsf:a:1 'setts=pts=N*1536:dts=N*1536:duration=1536' \
//  -bsf:a:2 'setts=pts=N*1536:dts=N*1536:duration=1536' \
//  -use_editlist 0 -map_metadata -1 -fflags +bitexact -flags:a +bitexact audio.mp4

use std::{
    io::Read,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

use analyzer_core::{AnalysisSession, EntityAnchor, FrameId, FrameKind, inspect_lineage_node};
use analyzer_decode::playback;
use analyzer_inputs::{
    Inputs, Movie,
    codecs::{AC3, EAC3, MP3},
};
use analyzer_playback::{
    AudioDecoder, AudioProgram, AudioPurpose, ChannelLayout, DecodeError, Playback, Speaker,
};
use analyzer_runtime::context::{AudioContextError, analyze_audio_context, decode_audio_interval};
use tokio_util::bytes::Bytes;

#[path = "audio/flac.rs"]
mod flac;
#[path = "audio/opus.rs"]
mod opus;

const MOVIE: &[u8] = include_bytes!("../../decode/tests/audio.mp4");

fn open(bytes: impl Into<Bytes>) -> AnalysisSession {
    Inputs::from_bytes("audio.mp4", bytes.into(), None).unwrap()
}

struct AudioChunk<'a> {
    channels: u8,
    sample_size: u16,
    config: &'a [u8],
    packets: &'a [&'a [u8]],
}

fn single_audio_chunk(
    kind: &[u8; 4],
    channels: u8,
    config: (&[u8; 4], &[u8]),
    ticks: u32,
    packets: &[&[u8]],
    edit: Option<(u32, u32)>,
) -> AnalysisSession {
    audio_movie(
        kind,
        config.0,
        &[(packets.len() as u32, ticks)],
        &[AudioChunk {
            channels,
            sample_size: 16,
            config: config.1,
            packets,
        }],
        edit,
    )
}

fn audio_movie(
    kind: &[u8; 4],
    config_box: &[u8; 4],
    durations: &[(u32, u32)],
    chunks: &[AudioChunk<'_>],
    edit: Option<(u32, u32)>,
) -> AnalysisSession {
    fn atom(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = ((payload.len() + 8) as u32).to_be_bytes();
        [size.as_slice(), kind, payload].concat()
    }
    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|n| n.to_be_bytes()).collect()
    }

    // One description per chunk. mdat precedes moov so a description
    // change cannot alter any of the sample offsets.
    let ftyp = atom(b"ftyp", b"isom\0\0\x02\0isomiso2mp41");
    let mut data = Vec::new();
    let mut sizes = Vec::new();
    let mut stsd = words(&[0, chunks.len() as u32]);
    let mut stsc = vec![0, chunks.len() as u32];
    let mut stco = vec![0, chunks.len() as u32];
    for (i, chunk) in chunks.iter().enumerate() {
        let index = (i + 1) as u32;
        let mut entry = words(&[
            0,
            1,
            0,
            0,
            u32::from(chunk.channels) << 16 | u32::from(chunk.sample_size),
            0,
            48_000 << 16,
        ]);
        entry.extend(atom(config_box, chunk.config));
        stsd.extend(atom(kind, &entry));
        stsc.extend([index, chunk.packets.len() as u32, index]);
        stco.push((ftyp.len() + 8 + data.len()) as u32);
        for bytes in chunk.packets {
            sizes.push(bytes.len() as u32);
            data.extend_from_slice(bytes);
        }
    }
    let mdat = atom(b"mdat", &data);
    let count = sizes.len() as u32;
    let mut stts = vec![0, durations.len() as u32];
    let mut duration = 0;
    assert_eq!(durations.iter().map(|&(n, _)| n).sum::<u32>(), count);
    for &(n, ticks) in durations {
        stts.extend([n, ticks]);
        duration += n * ticks;
    }
    let stbl = atom(
        b"stbl",
        &[
            atom(b"stsd", &stsd),
            atom(b"stts", &words(&stts)),
            atom(b"stsc", &words(&stsc)),
            atom(b"stsz", &[words(&[0, 0, count]), words(&sizes)].concat()),
            atom(b"stco", &words(&stco)),
        ]
        .concat(),
    );
    let dref = atom(
        b"dref",
        &[words(&[0, 1]), atom(b"url ", &words(&[1]))].concat(),
    );
    let minf = atom(
        b"minf",
        &[atom(b"smhd", &[0; 8]), atom(b"dinf", &dref), stbl].concat(),
    );
    let mdhd = atom(b"mdhd", &words(&[0, 0, 0, 48_000, duration, 0x55c4_0000]));
    let hdlr = atom(
        b"hdlr",
        &[vec![0; 8], b"soun".to_vec(), vec![0; 13]].concat(),
    );
    let mdia = atom(b"mdia", &[mdhd, hdlr, minf].concat());
    let identity = words(&[1 << 16, 0, 0, 0, 1 << 16, 0, 0, 0, 1 << 30]);
    let edts = edit.map_or_else(Vec::new, |(start, len)| {
        atom(
            b"edts",
            &atom(b"elst", &words(&[0, 1, len, start, 1 << 16])),
        )
    });
    let duration = edit.map_or(duration, |(_, len)| len);
    let tkhd = atom(
        b"tkhd",
        &[
            words(&[3, 0, 0, 1, 0, duration, 0, 0, 0, 1 << 24]),
            identity.clone(),
            vec![0; 8],
        ]
        .concat(),
    );
    let trak = atom(b"trak", &[tkhd, edts, mdia].concat());
    let mvhd = atom(
        b"mvhd",
        &[
            words(&[0, 0, 0, 48_000, duration, 1 << 16, 1 << 24, 0, 0]),
            identity,
            vec![0; 24],
            words(&[2]),
        ]
        .concat(),
    );
    let moov = atom(b"moov", &[mvhd, trak].concat());
    open([ftyp, mdat, moov].concat())
}

fn track(s: &AnalysisSession, source_id: u32) -> Vec<FrameId> {
    let t = s
        .tracks
        .iter()
        .find(|t| t.source_track_id == Some(source_id))
        .unwrap();
    s.track_frames(t.id)
        .iter()
        .copied()
        .filter(|&id| s.frame(id).unwrap().kind == FrameKind::Audio)
        .collect()
}

fn compressed(s: &AnalysisSession, ids: &[FrameId]) -> Vec<u8> {
    let mut result = Vec::new();
    for &id in ids {
        result.extend_from_slice(&s.sample_bytes(s.frame(id).unwrap(), 4096).unwrap());
    }
    result
}

fn he_aac_adts() -> AnalysisSession {
    Inputs::from_bytes(
        "ps.aac",
        Bytes::from_static(include_bytes!("../../decode/src/test_he_aac_v2.aac")),
        None,
    )
    .unwrap()
}

fn adts_packets(adts: &AnalysisSession) -> Vec<&[u8]> {
    adts.frames
        .iter()
        .map(|f| adts.source.slice(f.payload_range.clone()).unwrap())
        .collect()
}

// ES_Descriptor / MPEG-4 Audio DecoderConfig / explicit PS ASC /
// predefined SLConfig. The mono 24 kHz core produces 48 kHz stereo.
const PS_ESDS: [u8; 33] = [
    0, 0, 0, 0, 3, 27, 0, 0, 0, 4, 19, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5, 4, 0xeb,
    0x09, 0x88, 0, 6, 1, 2,
];

fn implicit_ps_esds() -> Vec<u8> {
    let mut implicit = PS_ESDS.to_vec();
    implicit[5] -= 2; // ES_Descriptor
    implicit[10] -= 2; // DecoderConfigDescriptor
    implicit[25] = 2; // DecoderSpecificInfo
    implicit.splice(26..30, [0x13, 0x08]);
    implicit
}

#[test]
fn aac_zero_duration_tail_respects_the_edit_at_both_sample_rates() {
    let adts = he_aac_adts();
    let source = adts_packets(&adts);
    let implicit = implicit_ps_esds();
    for (config, channels, rate) in [
        (implicit.as_slice(), 1, 24_000),
        (PS_ESDS.as_slice(), 2, 48_000),
    ] {
        for damaged in [true, false] {
            let mut packets = source.clone();
            packets.push(if damaged { &[0] } else { source[0] });
            for (end, samples) in [(12_288, 12_288usize), (12_799, 12_799), (200_000, 14_336)] {
                let movie = audio_movie(
                    b"mp4a",
                    b"esds",
                    &[(6, 2_048), (1, 0)],
                    &[AudioChunk {
                        channels,
                        sample_size: 16,
                        config,
                        packets: &packets,
                    }],
                    Some((0, end)),
                );
                let tail = track(&movie, 1)[6];
                let record = movie.mp4_record(tail).unwrap();
                assert_eq!(record.clock().unwrap().duration, 0);
                assert_eq!(movie.audio_duration_us(tail), Some(42_667));
                let count = samples - 12_288;
                let indexed = if rate == 24_000 {
                    count.div_ceil(2)
                } else {
                    count
                };
                let projection = movie.queries().container().unwrap();
                assert_eq!(
                    record.audible_samples(),
                    Some(0..indexed),
                    "rate {rate}, edit ends at {end}"
                );
                assert_eq!(projection.audible_samples(tail, rate), Some(0..indexed));
                assert_eq!(projection.audible_samples(tail, 48_000), Some(0..count));
                assert_eq!(
                    playback().audio().decode_audio(&movie, tail).is_err(),
                    damaged
                );
                let c = analyze_audio_context(playback().audio(), &movie, tail, 1, &false.into())
                    .unwrap();
                assert_eq!(c.samples(), samples, "rate {rate}, edit ends at {end}");
                assert_eq!(c.span(tail).is_some(), !damaged && count != 0);
                if damaged && count != 0 {
                    assert_eq!(
                        c.pcm.gaps.as_slice(),
                        std::slice::from_ref(&(12_288..samples))
                    );
                } else {
                    assert!(c.pcm.gaps.is_empty());
                }
            }
        }
    }
}

#[test]
fn mp3_zero_duration_tail_with_bad_main_data_is_only_one_missing_frame() {
    // MPEG-1 Layer III, 96 kb/s, 48 kHz stereo, silent granules.
    let mut good = [0; 288];
    good[..4].copy_from_slice(&[0xff, 0xfb, 0x74, 0x04]);
    let mut damaged = good;
    // The side information fits, but one data bit cannot encode the
    // first granule's long-block scale factors (scalefac_compress 15).
    damaged[7] = 1;
    damaged[10] = 0x78;
    let mut packets = vec![good.as_slice(); 6];
    packets.push(&damaged);
    // MPEG-1 Audio object type, no DecoderSpecificInfo.
    let esds = [
        0, 0, 0, 0, 3, 21, 0, 1, 0, 4, 13, 0x6b, 0x15, 0, 0, 0, 0, 1, 0x77, 0, 0, 1, 0x77, 0, 6, 1,
        2,
    ];
    let s = audio_movie(
        b"mp4a",
        b"esds",
        &[(6, 1152), (1, 0)],
        &[AudioChunk {
            channels: 2,
            sample_size: 16,
            config: &esds,
            packets: &packets,
        }],
        Some((0, 200_000)),
    );
    let tail = track(&s, 1)[6];
    assert!(!s.frame(tail).unwrap().is_corrupted);
    assert!(playback().audio().decode_audio(&s, tail).is_err());
    assert_eq!(s.audio_duration_us(tail), Some(24_000));
    let c = analyze_audio_context(playback().audio(), &s, tail, 1, &false.into()).unwrap();
    assert_eq!(c.samples(), 8_064);
    assert_eq!(c.pcm.gaps.as_slice(), std::slice::from_ref(&(6_912..8_064)));
    assert!(c.span(tail).is_none());
    assert_eq!(
        s.mp4_record(tail).unwrap().audible_samples(),
        Some(0..1_152)
    );
    assert_eq!(
        s.queries()
            .container()
            .unwrap()
            .audible_samples(tail, 1_000_000),
        Some(0..24_000)
    );
}

#[test]
fn ac3_zero_duration_tail_uses_the_in_band_frame_clock() {
    let src = open(MOVIE);
    let ids = track(&src, 2);
    let cfg = src.mp4_record(ids[0]).unwrap().config.unwrap();
    let dac3 = &MOVIE[src.frame(cfg).unwrap().byte_range.clone()];
    let packets: Vec<_> = ids[..3]
        .iter()
        .map(|&id| &MOVIE[src.frame(id).unwrap().byte_range.clone()])
        .collect();
    for (end, count) in [(3_072, 0), (3_199, 127), (200_000, 1_536)] {
        let s = audio_movie(
            b"ac-3",
            b"dac3",
            &[(2, 1536), (1, 0)],
            &[AudioChunk {
                channels: 6,
                sample_size: 16,
                config: dac3,
                packets: &packets,
            }],
            Some((0, end)),
        );
        let tail = track(&s, 1)[2];
        assert_eq!(
            s.mp4_record(tail).unwrap().audible_samples(),
            Some(0..count)
        );
        let c = analyze_audio_context(playback().audio(), &s, tail, 1, &false.into()).unwrap();
        assert_eq!(c.samples(), 3_072 + count);
        assert!(c.pcm.gaps.is_empty());
    }
}

#[test]
fn he_aac_v2_in_mp4_preserves_the_adts_output_and_ps_source_bits() {
    use wire_codec::BitHit;

    let adts = he_aac_adts();
    let packets = adts_packets(&adts);
    let esds = PS_ESDS;
    let movie = single_audio_chunk(b"mp4a", 2, (b"esds", &esds), 2_048, &packets, None);
    let ids = track(&movie, 1);
    assert_eq!(ids.len(), 6);
    let t = &movie.tracks[0];
    assert_eq!(t.codec, analyzer_inputs::codecs::AAC);
    assert_eq!((t.sample_rate, t.channels), (Some(48_000), Some(2)));
    assert_eq!(t.decoder_config.as_deref(), Some(&esds[26..30]));
    assert!(
        t.container_info
            .as_ref()
            .unwrap()
            .capabilities
            .preview_compatible
    );
    let mut reference = playback().audio();
    let mut expected = Vec::new();
    for (&id, source) in ids.iter().zip(adts.frames.iter()) {
        assert_eq!(movie.audio_duration_us(id), Some(42_667));
        assert_eq!(
            movie.mp4_record(id).unwrap().audible_samples(),
            Some(0..2_048)
        );
        expected.extend(reference.decode_audio(&adts, source.id).unwrap().samples);
    }
    let id = ids[5];
    let context =
        analyze_audio_context(playback().audio(), &movie, id, 1, &AtomicBool::new(false)).unwrap();
    assert_eq!(context.skipped, 0);
    assert_eq!(context.samples(), 6 * 2_048);
    assert_eq!(context.pcm.layout, ChannelLayout::stereo());
    assert_eq!(context.pcm.samples, expected);
    assert_eq!(context.frame_sample(5 * 2_048), Some((id, 0)));

    // Same packets. The ASC declares only the mono 24 kHz LC core.
    // The SBR/PS extension becomes known when a packet is decoded.
    let implicit = implicit_ps_esds();
    let core = single_audio_chunk(b"mp4a", 1, (b"esds", &implicit), 2_048, &packets, None);
    let core_ids = track(&core, 1);
    let core_id = core_ids[5];
    assert_eq!(core.tracks[0].sample_rate, Some(24_000));
    assert_eq!(
        core.mp4_record(core_id).unwrap().audible_samples(),
        Some(0..1_024)
    );
    let decoded = analyze_audio_context(
        playback().audio(),
        &core,
        core_id,
        1,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(decoded.pcm.sample_rate, 48_000);
    assert_eq!(decoded.samples(), 6 * 2_048);
    assert_eq!(decoded.frame_sample(2_047), Some((core_ids[0], 2_047)));
    assert_eq!(decoded.pcm.samples, expected);

    // A movie or media tick can be half a core sample. Rounding the
    // interval to 24 kHz before the decoder reports 48 kHz loses an endpoint.
    for (skip, play) in [(0, 12_287), (1, 12_287), (3, 12_281)] {
        let trimmed = single_audio_chunk(
            b"mp4a",
            1,
            (b"esds", &implicit),
            2_048,
            &packets,
            Some((skip, play)),
        );
        let frames = track(&trimmed, 1);
        let clipped = analyze_audio_context(
            playback().audio(),
            &trimmed,
            frames[5],
            1,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(clipped.samples(), play as usize);
        assert_eq!(clipped.frame_sample(0), Some((frames[0], skip as usize)));
        assert!(clipped.pcm.samples == expected[2 * skip as usize..2 * (skip + play) as usize]);
    }

    // A damaged, fully trimmed sample has no presentation time. Keep
    // MP4's edit authoritative even though decoding cannot inspect it.
    let mut padded = packets.clone();
    padded.extend([&[][..], packets[0]]);
    let movie = single_audio_chunk(
        b"mp4a",
        1,
        (b"esds", &implicit),
        2_048,
        &padded,
        Some((0, 12_288)),
    );
    let frames = track(&movie, 1);
    assert!(movie.frame(frames[6]).unwrap().is_corrupted);
    assert_eq!(
        movie
            .queries()
            .container()
            .unwrap()
            .audible_samples(frames[6], 48_000),
        Some(0..0)
    );
    let c = analyze_audio_context(playback().audio(), &movie, frames[6], 1, &false.into()).unwrap();
    assert_eq!(c.samples(), 12_288);
    assert!(c.pcm.gaps.is_empty());
    assert!(c.pcm.samples == expected);

    // Long enough that a one-second window fits without borrowing time
    // at EOF. An odd output tick cannot be rounded to a 24 kHz core tick.
    let extended = packets.repeat(5);
    for skip in [1, 3, 2_047] {
        let trimmed = single_audio_chunk(
            b"mp4a",
            1,
            (b"esds", &implicit),
            2_048,
            &extended,
            Some((skip, 48_000)),
        );
        let frames = track(&trimmed, 1);
        for &selected in &frames[..2] {
            let clipped = analyze_audio_context(
                playback().audio(),
                &trimmed,
                selected,
                1,
                &AtomicBool::new(false),
            )
            .unwrap();
            let skip = skip as usize;
            assert_eq!(clipped.frame_sample(0), Some((frames[0], skip)));
            assert_eq!(clipped.samples(), 48_000);
            assert!(clipped.pcm.samples.starts_with(&expected[skip * 2..]));
            assert_eq!(
                clipped.frame_sample(47_999),
                Some((frames[(skip + 47_999) / 2048], (skip + 47_999) % 2048))
            );
        }
    }

    // Switch sample descriptions mid-track. Neither the first nor the
    // final declared clock is a valid substitute for each packet's binding.
    for reverse in [false, true] {
        let mut chunks = [
            AudioChunk {
                channels: 1,
                sample_size: 16,
                config: &implicit,
                packets: &packets[..2],
            },
            AudioChunk {
                channels: 2,
                sample_size: 16,
                config: &esds,
                packets: &packets[2..],
            },
        ];
        if reverse {
            chunks[0].packets = &packets[2..];
            chunks[1].packets = &packets[..2];
            chunks.reverse();
        }
        let changed = audio_movie(
            b"mp4a",
            b"esds",
            &[(packets.len() as u32, 2_048)],
            &chunks,
            Some((0, 8_191)),
        );
        let ids = track(&changed, 1);
        assert_eq!(ids.len(), 6);
        assert_ne!(
            changed.audio_configuration(ids[1]),
            changed.audio_configuration(ids[2])
        );
        let projection = changed.queries().container().unwrap();
        for (id, end) in ids.into_iter().zip([2048, 2048, 2048, 2047, 0, 0]) {
            assert_eq!(projection.audible_samples(id, 48_000), Some(0..end));
        }
    }

    let selected = playback().audio().decode_audio(&movie, id).unwrap();
    let probe = selected.probe.unwrap();
    let ps = probe
        .regions
        .iter()
        .find(|r| r.label.starts_with("Parametric stereo"))
        .unwrap();
    assert!(
        ps.series
            .iter()
            .any(|s| s.label == "Inter-channel coherence")
    );
    let unit = movie
        .sub_unit(movie.frame(id).unwrap().sub_units[0])
        .unwrap();
    let stack = movie.resolve_lineage(EntityAnchor::Frame(id));
    let initial = inspect_lineage_node(&movie, stack.active_node().unwrap()).unwrap();
    let region = initial.region_for_unit(&movie, unit.id).unwrap();
    let read = playback().unit_inspector(&movie, unit.id).unwrap();
    let more = read(&movie, unit, None, &mut || false).unwrap();
    let expanded = initial.with_unit_page(&movie, region, more).unwrap();
    assert_eq!(initial.raw_bytes, expanded.raw_bytes);
    assert!(expanded.unit_error(unit.id).is_none());
    let header = expanded.tree.find_by_path("enable_ps_header").unwrap();
    assert_eq!(
        expanded.tree.node_at_bit(header.span.start),
        BitHit::Node(header.id)
    );
    let bit = unit.byte_range.start as u64 * 8 + header.span.start.to_wire_bits();
    assert!(
        ps.sources
            .iter()
            .any(|s| s.frame_id == id && s.bits.contains(&bit))
    );
}

#[test]
fn waveform_and_bytes_are_independent_of_elementary_or_mp4_framing() {
    use analyzer_core::export::{ExportRange, ExportTracks, export_sample_bytes};
    use analyzer_inputs::formats;

    let s = open(MOVIE);
    for (source_id, format) in [(1, formats::MP3), (2, formats::AC3), (3, formats::EAC3)] {
        let ids = track(&s, source_id);
        let raw = compressed(&s, &ids);
        let bare = Inputs::from_bytes("unknown", raw.clone().into(), None).unwrap();
        assert_eq!(bare.format, format);
        assert_eq!(bare.frames.len(), ids.len());
        assert_eq!(bare.tracks[0].sample_rate, Some(48_000));
        assert_eq!(
            bare.tracks[0].channels,
            s.frame(ids[0])
                .and_then(|f| s.track(f.track_id))
                .and_then(|t| t.channels)
        );
        let full = |s: &AnalysisSession| ExportRange {
            start_frame: 0,
            end_frame: s.frames.len() - 1,
            snap_to_gop_idr: false,
        };
        assert_eq!(
            export_sample_bytes(&bare, full(&bare)).unwrap().as_ref(),
            raw
        );
        let tracks = ExportTracks {
            video: None,
            audio: Some(s.frame(ids[0]).unwrap().track_id),
        };
        let mut original = playback().audio();
        let mut elementary = playback().audio();
        for (index, &id) in ids.iter().enumerate() {
            let raw_id = FrameId(index as u32);
            assert_eq!(bare.audio_configuration(raw_id), Some(raw_id));
            assert_eq!(
                bare.frame_time(raw_id).unwrap().micros(),
                s.frame_time(id).unwrap().micros()
            );
            let expected = original.decode_audio(&s, id).unwrap();
            let got = elementary.decode_audio(&bare, raw_id).unwrap();
            assert_eq!(got.layout, expected.layout);
            assert!(got.samples == expected.samples);
        }
        // The file-local decoder has no transport sample-entry writer.
        if format == formats::EAC3 {
            assert!(matches!(
                s.export_plan(full(&s).with_tracks(tracks)),
                Err(analyzer_core::AnalyzerError::InvalidRange(_))
            ));
            continue;
        }
        let exported = export_sample_bytes(&s, full(&s).with_tracks(tracks)).unwrap();
        let remux = open(exported);
        assert_eq!(remux.tracks.len(), 1);
        let remux_ids: Vec<_> = remux
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Audio)
            .map(|f| f.id)
            .collect();
        assert_eq!(compressed(&remux, &remux_ids), raw);
        assert_eq!(remux_ids.len(), ids.len());
        let mut remuxed = playback().audio();
        for (index, &id) in ids.iter().enumerate() {
            let output = remux_ids[index];
            assert_eq!(
                remux.frame_time(output).unwrap().micros(),
                s.frame_time(id).unwrap().micros()
            );
            let expected = original.decode_audio(&s, id).unwrap();
            let got = remuxed.decode_audio(&remux, output).unwrap();
            assert_eq!(got.layout, expected.layout);
            assert!(got.samples == expected.samples);
        }
        if source_id == 1 {
            let start = ids
                .iter()
                .position(|&id| {
                    let chunk = playback().audio().decode_audio(&s, id).unwrap();
                    chunk
                        .probe
                        .unwrap()
                        .sources
                        .iter()
                        .any(|source| source.frame_id != id)
                })
                .unwrap();
            assert!(
                s.export_plan(
                    ExportRange {
                        start_frame: ids[start].0 as usize,
                        ..full(&s)
                    }
                    .with_tracks(tracks)
                )
                .is_err()
            );
            assert!(
                bare.export_plan(ExportRange {
                    start_frame: start,
                    ..full(&bare)
                })
                .is_err()
            );
        }
    }
}

// ffmpeg -v error -f lavfi -i 'aevalsrc=if(lt(t\,0.6)\,0\,0.15*sin(2*PI*440*t)):s=22050:d=1' \
//   -c:a libmp3lame -b:a 8k -write_xing 0 -id3v2_version 0 -map_metadata -1 -fflags +bitexact reservoir.mp3
#[test]
fn low_rate_seek_restores_distant_reservoir_bytes_and_preserves_metadata_boundaries() {
    const BURST: &[u8] = include_bytes!("../../decode/tests/reservoir.mp3");
    use analyzer_inputs::{formats, targets};
    let tag = b"ID3\x04\0\0\0\0\0\x03abc";
    let mut data = [tag.as_slice(), tag.as_slice(), BURST, b"TAG"].concat();
    data.resize(tag.len() * 2 + BURST.len() + 128, 0);
    let session = Inputs::from_bytes("recording", data.into(), None).unwrap();
    assert_eq!(session.format, formats::MP3);
    assert_eq!(session.frames.len(), 41);
    assert_eq!(session.frames[0].byte_range.start, 2 * tag.len());
    assert_eq!(session.packets.len(), 44);
    for (n, target) in [
        (0, targets::ID3V2),
        (1, targets::ID3V2),
        (43, targets::ID3V1),
    ] {
        let p = &session.packets[n];
        assert!(p.frame_id.is_none());
        let stack = session.resolve_lineage(EntityAnchor::Packet(p.id));
        let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        assert_eq!(view.target, target);
        assert_eq!(view.raw_bytes.len(), p.byte_range.len());
        assert!(view.error_message.is_none());
    }
    let mut sequential = playback().audio();
    let mut max_age = 0;
    let (mut previous, mut older) = (Vec::new(), Vec::new());
    for frame in session.frames.iter() {
        assert_eq!(
            session.frame_time(frame.id).unwrap().ticks,
            frame.index as u64 * 576
        );
        let reference = sequential.decode_audio(&session, frame.id).unwrap();
        let seek = playback().audio().decode_audio(&session, frame.id).unwrap();
        assert!(reference.samples == seek.samples, "seek {}", frame.index);
        let evidence = seek.probe.unwrap();
        assert_eq!(evidence.windows, reference.probe.unwrap().windows);
        let history = |index: usize| {
            evidence.windows[index]
                .previous
                .as_ref()
                .map(|term| term.sources.as_ref())
                .unwrap_or_default()
        };
        let mut expected = previous.clone();
        expected.extend_from_slice(&older);
        assert_eq!(history(0), expected);
        if !older.is_empty() {
            assert_eq!(evidence.windows[1].first_sample, 480);
            assert_eq!(history(1), previous);
        }
        older = previous;
        previous = evidence.windows[0].current.sources.to_vec();
        for part in &evidence.sources {
            max_age = max_age.max(frame.id.0 - part.frame_id.0);
            let origin = session.frame(part.frame_id).unwrap();
            assert!(part.bits.start >= origin.payload_range.start as u64 * 8);
            assert!(part.bits.end <= origin.payload_range.end as u64 * 8);
        }
    }
    assert!(
        max_age >= 18,
        "oldest physical source was {max_age} frames ago"
    );
    let id = FrameId(23);
    let mut attempts = 0;
    let cancelled = sequential.decode_request(&session, id, AudioPurpose::Analysis, &mut || {
        attempts += 1;
        attempts > 8
    });
    assert!(matches!(cancelled, Err(DecodeError::Cancelled)));
    assert!(sequential.decode_audio(&session, id).is_ok());
    let start = session.frames[23].byte_range.start - 2 * tag.len();
    let short = Inputs::from_bytes("seek.mp3", Bytes::from_static(&BURST[start..]), None).unwrap();
    assert!(playback().audio().decode_audio(&short, FrameId(0)).is_err());
    let stack = short.resolve_lineage(EntityAnchor::Frame(FrameId(0)));
    let view = inspect_lineage_node(&short, stack.active_node().unwrap()).unwrap();
    assert_eq!(view.target, targets::MP3_FRAME);
    assert!(
        view.tree
            .find_by_path("side_info.main_data_begin")
            .is_some()
    );
}

#[test]
fn native_pcm_seeks_spectra_and_windows_survive_track_changes() {
    let s = open(MOVIE);
    assert_eq!(s.tracks.len(), 3);
    assert_eq!(s.tracks[0].codec, MP3);
    assert_eq!(s.tracks[1].codec, AC3);
    assert_eq!(s.tracks[2].codec, EAC3);
    assert!(
        s.tracks[2]
            .container_info
            .as_ref()
            .unwrap()
            .capabilities
            .preview_compatible
    );
    let mp3 = track(&s, 1);
    let ac3 = track(&s, 2);
    let eac3 = track(&s, 3);
    assert_eq!((mp3.len(), ac3.len(), eac3.len()), (17, 13, 13));
    let mut worker = playback().audio();
    // RMS per channel of physical packet 7 from FFmpeg's pcm_f32le output.
    // Small AC-3 differences depend on the independent decoder's dither.
    for (ids, count, layout, rms, tone) in [
        (
            &mp3,
            1152,
            ChannelLayout::stereo(),
            &[0.107493, 0.1477899][..],
            &[750., 1500.][..],
        ),
        (
            &ac3,
            1536,
            ChannelLayout::surround_5_1(),
            &[
                0.0707113, 0.0848516, 0.0989937, 0.1131372, 0.1272773, 0.141421,
            ][..],
            &[375., 750., 1125., 62.5, 1500., 1875.][..],
        ),
        (
            &eac3,
            1536,
            ChannelLayout::mono(),
            &[0.08836859][..],
            &[250.][..],
        ),
    ] {
        assert!(matches!(
            Playback::default().audio().decode_audio(&s, ids[0]),
            Err(DecodeError::UnsupportedTrack(_))
        ));
        let mut expected = Vec::new();
        for (i, &id) in ids.iter().enumerate() {
            let packet = s.mp4_record(id).unwrap();
            assert_eq!(packet.pts_ns, (i * count * 1_000_000 / 48) as u64);
            assert_eq!(packet.dts_ns, packet.pts_ns);
            assert_eq!(
                s.audio_duration_us(id),
                Some((count * 1_000_000 / 48_000) as u64)
            );
            let pcm = worker
                .decode_request(&s, id, AudioPurpose::Pcm, &mut || false)
                .unwrap();
            assert_eq!(pcm.sample_rate, 48_000);
            assert_eq!(pcm.layout, layout);
            assert_eq!(pcm.samples.len(), count * layout.len());
            assert!(pcm.probe.is_none());
            assert!(pcm.samples.iter().all(|v| v.is_finite()));
            expected.push(pcm.samples);
        }
        for i in [7, 0, 2, ids.len() - 1, 4, 1] {
            let pcm = worker.decode_audio(&s, ids[i]).unwrap();
            assert_eq!(pcm.samples, expected[i], "seek {i}");
            let analysis = pcm.analysis();
            assert_eq!(analysis.samples_per_channel, count);
            assert_eq!(analysis.layout, layout);
            let probe = analysis.probe.unwrap();
            assert_eq!(
                probe
                    .sources
                    .iter()
                    .map(|s| s.bits.end - s.bits.start)
                    .sum::<u64>()
                    > 0,
                !probe.sources.is_empty()
            );
            if i == 7 {
                for (ch, plane) in analysis.channels.iter().enumerate() {
                    assert!(
                        (plane.rms - rms[ch]).abs() < 0.0002,
                        "channel {ch}, RMS {}",
                        plane.rms
                    );
                    let hz = plane.spectrum.peak_hz.unwrap();
                    assert!((hz - tone[ch]).abs() < 3., "channel {ch}, frequency {hz}");
                }
                if count == 1152 {
                    let individual = probe
                        .regions
                        .iter()
                        .filter(|r| {
                            matches!(r.channels, analyzer_playback::AudioChannels::Output(_))
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(individual.len(), 4);
                    assert_eq!(individual[2].samples, 576..1152);
                    assert!(probe.sources.iter().any(|a| a.frame_id < ids[i]));
                    for r in individual {
                        assert!(!r.series[0].values.is_empty());
                        let bits: u64 = r.sources.iter().map(|s| s.bits.end - s.bits.start).sum();
                        assert_eq!(r.fields[1].1, format!("{bits} bits"));
                    }
                } else {
                    assert_eq!(
                        probe
                            .regions
                            .iter()
                            .filter(|r| r.series.is_empty() && !r.sources.is_empty())
                            .count(),
                        6
                    );
                    assert_eq!(probe.regions[0].samples, 0..256);
                    assert_eq!(probe.regions.last().unwrap().samples, 1280..1536);
                    if ids == &ac3 {
                        assert!(
                            probe
                                .regions
                                .iter()
                                .any(|r| r.label.ends_with("LFE") && r.series[0].values.len() == 7)
                        );
                    } else {
                        assert_eq!(probe.title, "E-AC-3");
                        // A mono spectral view identifies the same coded block
                        // as its header, without contributing another block.
                        assert_eq!(probe.regions.len(), 12);
                        for block in probe.regions.as_chunks::<2>().0 {
                            assert!(!block[1].series.is_empty());
                            assert_eq!(block[1].sources, block[0].sources);
                            assert_eq!(block[1].samples, block[0].samples);
                        }
                        assert!(
                            probe
                                .fields
                                .iter()
                                .any(|(k, v)| *k == "Output" && v.contains("primary"))
                        );
                    }
                }
            }
        }
        let context =
            analyze_audio_context(playback().audio(), &s, ids[7], 1, &AtomicBool::new(false))
                .unwrap();
        assert_eq!(context.skipped, 0);
        assert_eq!(context.pcm.layout, layout);
        assert!(context.pcm.probe.is_none());
        assert_eq!(context.channels.len(), layout.len());
        assert_eq!(context.samples(), ids.len() * count);
        assert_eq!(context.frame_sample(7 * count + 17), Some((ids[7], 17)));
        assert!(context.pcm.samples.iter().eq(expected.iter().flatten()));
    }
    let first = worker.decode_audio(&s, mp3[7]).unwrap();
    assert_eq!(first.layout, ChannelLayout::stereo());
    assert_eq!(first.probe.unwrap().title, "MPEG Audio Layer III");
}

#[test]
fn an_empty_unit_prefix_preserves_its_typed_verdict_and_diagnostics() {
    use analyzer_core::{DecodeState, InspectMessage, format_view_text};
    use wire_codec::{NodeId, NodeStatus, SyntaxDiagnostic};
    let s = open(MOVIE);
    let id = track(&s, 3)[2];
    let unit = s.sub_unit(s.frame(id).unwrap().sub_units[0]).unwrap();
    let stack = s.resolve_lineage(EntityAnchor::Frame(id));
    let initial = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
    let region = initial.region_for_unit(&s, unit.id).unwrap();
    let read = playback().unit_inspector(&s, unit.id).unwrap();
    let mut detail = read(&s, unit, None, &mut || false).unwrap();
    let field = initial.tree.get(region.branch).unwrap();
    let branch = detail
        .tree
        .nodes
        .iter()
        .find(|n| n.parent == Some(NodeId(0)) && n.desc == field.desc)
        .unwrap()
        .id;
    detail.tree.clear_children(branch).unwrap();
    let wrapper = &mut detail.tree.nodes[branch.index()];
    wrapper.value = wire_codec::SyntaxValue::Group;
    // An empty successful page cannot displace richer record syntax.
    assert!(initial.with_unit_page(&s, region, detail.clone()).is_err());
    let mut budget = detail.clone();
    budget.tree.output_budget_exhausted = true;
    let limited = initial.with_unit_page(&s, region, budget).unwrap();
    assert_eq!(limited.inspection_summary().decode, DecodeState::Ok);
    assert!(limited.tree.output_budget_exhausted);

    let unsupported = InspectMessage::Unsupported {
        summary: "test tool".into(),
        cause: yams_diagnostics::reason!("test.audio_tool"),
    };
    detail.error_message = Some(unsupported.clone());
    let unlocated = initial.with_unit_page(&s, region, detail.clone()).unwrap();
    assert_eq!(unlocated.unit_error(unit.id), Some(&unsupported));
    assert!(format_view_text(&unlocated).contains("does not support"));
    assert_eq!(unlocated.first_invalid_unit(), None);
    let mut invalid = detail.clone();
    invalid.error_message = Some(InspectMessage::Invalid("bad field".into()));
    let unlocated = initial.with_unit_page(&s, region, invalid).unwrap();
    assert_eq!(unlocated.first_invalid_unit(), Some("bad field"));
    let summary = unlocated.coverage_summary().unwrap();
    assert_eq!(summary.decode, DecodeState::Failed);
    assert!(summary.coverage.failed_child.is_none());
    detail.tree.nodes[branch.index()].status = NodeStatus::Invalid;
    let span = detail.tree.nodes[branch.index()].span;
    detail
        .tree
        .diagnostics
        .push(SyntaxDiagnostic::error(branch, span, "test tool".into()));
    let expanded = initial.with_unit_page(&s, region, detail.clone()).unwrap();
    assert_eq!(expanded.unit_error(unit.id), Some(&unsupported));
    assert_eq!(
        expanded.inspection_summary().decode,
        DecodeState::Unsupported
    );
    assert!(
        expanded
            .tree
            .diagnostics
            .iter()
            .any(|d| d.node_id == region.branch && d.span == span.shifted_bytes(region.start))
    );
    let text = format_view_text(&expanded);
    assert!(
        text.contains("does not support") && !text.contains("parse error"),
        "{text}"
    );
    detail.error_message = Some(InspectMessage::Invalid("bad field".into()));
    let invalid = initial.with_unit_page(&s, region, detail).unwrap();
    assert_eq!(invalid.inspection_summary().decode, DecodeState::Failed);
    assert!(format_view_text(&invalid).contains("parse error"));
}

#[test]
fn contextual_audio_syntax_expands_in_place_and_keeps_coordinates_separate() {
    let s = open(MOVIE);
    for source_id in [1, 2, 3] {
        let id = track(&s, source_id)[7];
        let unit_id = s.frame(id).unwrap().sub_units[0];
        let unit = s.sub_unit(unit_id).unwrap();
        let read = playback().unit_inspector(&s, unit_id).unwrap();
        assert!(Playback::default().unit_inspector(&s, unit_id).is_none());
        assert!(read(&s, unit, None, &mut || true).is_err());
        for anchor in [EntityAnchor::SubUnit(unit_id), EntityAnchor::Frame(id)] {
            let stack = s.resolve_lineage(anchor);
            let initial = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
            let region = initial.region_for_unit(&s, unit_id).unwrap();
            let more = read(&s, unit, None, &mut || false).unwrap();
            // An unlocated recovered failure belongs to this entire unit.
            // The wrapper and the branch itself are not selected for grafting.
            let mut limited = more.clone();
            limited.tree.output_budget_exhausted = true;
            limited.tree.omitted_child_failure = true;
            let page = initial.with_unit_page(&s, region, limited).unwrap();
            let summary = page.coverage_summary().unwrap();
            assert_eq!(summary.decode, analyzer_core::DecodeState::Failed);
            assert!(summary.coverage.budget_exhausted);
            assert_eq!(
                summary.coverage.failed_child,
                Some(wire_codec::ChildFailure::Omitted)
            );
            assert!(page.unit_error(unit_id).is_none());
            let expanded = initial.with_unit_page(&s, region, more).unwrap();
            assert_eq!(expanded.raw_bytes, initial.raw_bytes);
            assert!(!initial.unit_loaded(unit_id));
            assert!(expanded.unit_loaded(unit_id));
            assert!(expanded.unit_error(unit_id).is_none());
            assert!(!expanded.tree.output_budget_exhausted);
            if source_id == 1 {
                assert_eq!(expanded.tree.attachments.len(), 1);
                let a = &expanded.tree.attachments[0];
                let data = expanded.attachment(a.parent_node, 0).unwrap();
                assert!(data.backing.local_byte(unit.byte_range.start).is_none());
                assert!(data.tree.nodes.len() > 10);
                assert_eq!(
                    data.tree.root().unwrap().span.byte_range(),
                    0..data.raw_bytes.len()
                );
                assert!(!data.tree.output_budget_exhausted);
            } else {
                for i in 0..6 {
                    let prefix = if source_id == 3 {
                        "substreams.frame[0].syncframe."
                    } else {
                        ""
                    };
                    let block = expanded
                        .tree
                        .find_by_path(&format!("{prefix}body.bits.audblk[{i}]"))
                        .unwrap();
                    assert!(block.span.wire_bits() > 0);
                }
            }
        }
    }
}

/// Repackage the same access units in pairs in FLV, or in three reordered
/// RTP packets each. Neither path can use the containing record as a sample.
fn packetized_mp3(movie: &AnalysisSession, ids: &[FrameId]) -> [AnalysisSession; 2] {
    use tokio_util::bytes::{BufMut, BytesMut};
    let mut flv = BytesMut::from(&b"FLV\x01\x04\0\0\0\x09\0\0\0\0"[..]);
    for (i, pair) in ids.chunks(2).enumerate() {
        let bytes = compressed(movie, pair);
        let len = 1 + bytes.len() as u32;
        flv.put_u8(8);
        flv.extend_from_slice(&len.to_be_bytes()[1..]);
        flv.extend_from_slice(&(48 * i as u32).to_be_bytes()[1..]);
        flv.put_u32(0);
        flv.put_u8(0x2f);
        flv.extend_from_slice(&bytes);
        flv.put_u32(11 + len);
    }
    let mut pcap = BytesMut::new();
    pcap.put_u32_le(0xa1b2c3d4);
    pcap.put_u16_le(2);
    pcap.put_u16_le(4);
    pcap.put_u64_le(0);
    pcap.put_u32_le(65_535);
    pcap.put_u32_le(101); // LINKTYPE_RAW
    for (n, &id) in ids.iter().enumerate() {
        let payload = movie.sample_bytes(movie.frame(id).unwrap(), 4096).unwrap();
        let starts = [0, 68, 137, payload.len()];
        for (order, part) in [0, 2, 1].into_iter().enumerate() {
            let bytes = &payload[starts[part]..starts[part + 1]];
            let len = 44 + bytes.len() as u16;
            pcap.put_u32_le(1);
            pcap.put_u32_le((n * 24_000 + order * 100) as u32);
            pcap.put_u32_le(len.into());
            pcap.put_u32_le(len.into());
            pcap.put_u16(0x4500);
            pcap.put_u16(len);
            pcap.put_u32(0);
            pcap.put_u32(0x40110000);
            pcap.extend_from_slice(&[10, 0, 0, 1, 10, 0, 0, 2]);
            pcap.put_u16(5000);
            pcap.put_u16(8000);
            pcap.put_u16(len - 20);
            pcap.put_u16(0);
            pcap.put_u16(0x800e);
            pcap.put_u16((3 * n + part) as u16);
            pcap.put_u32(2160 * n as u32);
            pcap.put_u32(0x11223344);
            pcap.put_u16(0);
            pcap.put_u16(starts[part] as u16);
            pcap.extend_from_slice(bytes);
        }
    }
    [
        Inputs::from_bytes("paired.flv", flv.freeze(), None).unwrap(),
        Inputs::from_bytes("split.pcap", pcap.freeze(), None).unwrap(),
    ]
}

#[test]
fn mp3_history_keeps_the_previous_stereo_mode_even_with_empty_main_data() {
    // MPEG-1 96 kb/s at 48 kHz. Keep both channels silent so that only
    // the two independent side-info fields can identify the contributors.
    let stereo = {
        let mut bytes = vec![0xff, 0xfb, 0x74, 0x04];
        bytes.resize(288, 0);
        bytes
    };
    let mut joint = stereo.clone();
    joint[3] = 0x64; // joint stereo with mid/side enabled
    let bytes = [stereo.as_slice(), &joint, &stereo].concat();
    let s = Inputs::from_bytes("mode.mp3", bytes.into(), None).unwrap();
    for (n, shared) in [(1, true), (2, false)] {
        let a = playback()
            .audio()
            .decode_audio(&s, FrameId(n))
            .unwrap()
            .analysis();
        let window = |channel| {
            a.region_page(Some(channel), Some(480), 0, 1)
                .window
                .unwrap()
        };
        let left = window(0);
        let right = window(1);
        assert_eq!(left.current.sources == right.current.sources, shared);
        assert_eq!(left.current.sources.len(), if shared { 2 } else { 1 });
        let l = left.previous.unwrap();
        let r = right.previous.unwrap();
        assert_eq!(l.sources == r.sources, !shared);
        assert_eq!(l.sources.len(), if shared { 1 } else { 2 });
        assert_eq!(l.value, 0.0);
        assert_eq!(l.sources[0].frame_id, FrameId(n - 1));
    }
}

#[test]
fn mp3_history_tracks_the_synthesis_delay_across_pcm_only_preroll_and_seeks() {
    let s = open(MOVIE);
    let ids = track(&s, 1);
    let mut cursor = playback().audio();
    let initial = cursor.decode_audio(&s, ids[0]).unwrap().analysis();
    for channel in 0..2 {
        let first = initial
            .region_page(Some(channel), Some(0), 0, 1)
            .window
            .unwrap();
        assert!(first.previous.is_none());
        let next = initial
            .region_page(Some(channel), Some(576), 0, 1)
            .window
            .unwrap();
        assert_eq!(next.previous.unwrap().sources, first.current.sources);
    }
    for &id in &ids[1..6] {
        let pcm = cursor
            .decode_request(&s, id, AudioPurpose::Pcm, &mut || false)
            .unwrap();
        assert!(pcm.probe.is_none());
    }
    let prior = cursor.fresh().decode_audio(&s, ids[5]).unwrap().analysis();
    let warm = cursor.decode_audio(&s, ids[6]).unwrap().analysis();
    let seek = cursor.fresh().decode_audio(&s, ids[6]).unwrap().analysis();
    for channel in 0..2 {
        let window = |a: &analyzer_playback::AudioAnalysis, sample| {
            a.region_page(Some(channel), Some(sample), 0, 1)
                .window
                .unwrap()
        };
        let older = window(&prior, 0).current.sources;
        let recent = window(&prior, 576).current.sources;
        let head = window(&warm, 0).current.sources;
        let tail = window(&warm, 576).current.sources;
        assert_eq!(older[0].frame_id, ids[5]);
        assert_eq!(recent[0].frame_id, ids[5]);
        assert_eq!(head[0].frame_id, ids[6]);
        assert_eq!(tail[0].frame_id, ids[6]);
        assert_ne!(older[0].bits, recent[0].bits);
        for (base, current, last, penultimate) in [
            (0, head.clone(), recent.clone(), older),
            (576, tail, head, recent),
        ] {
            for offset in [0, 479, 480, 575] {
                let sample = base + offset;
                let result = window(&warm, sample);
                assert_eq!(result, window(&seek, sample));
                assert_eq!(
                    result.first_sample,
                    base + if offset < 480 { 0 } else { 480 }
                );
                assert_eq!(result.current.sources, current);
                let history = result.previous.unwrap();
                let mut expected = last.to_vec();
                if offset < 480 {
                    expected.retain(|src| !penultimate.iter().any(|part| part.covers(src)));
                    expected.extend_from_slice(&penultimate);
                }
                assert_eq!(history.sources.as_ref(), expected);
                assert_eq!(
                    (result.current.value + history.value) as f32,
                    warm.sample(channel, sample).unwrap()
                );
            }
        }
    }
}

#[test]
fn reused_mp3_scales_keep_exact_physical_fragments_across_the_reservoir() {
    // MPEG-1 mono, 160 kb/s at 48 kHz. Frame 1 borrows one byte.
    // scfsi 1101 copies bands 0..11 and 16..21. The middle group
    // is transmitted again with two bits per scale in granule 1.
    let mut frame = vec![0xff, 0xfb, 0xa4, 0xc4];
    frame.resize(480, 0);
    let mut bytes = frame.repeat(3);
    bytes[484..501].copy_from_slice(&[
        0x00, 0x83, 0x40, 0x54, 0x00, 0x00, 0xa0, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x24, 0x00,
        0x00, 0x00,
    ]);
    let session = Inputs::from_bytes("scfsi.mp3", bytes.into(), None).unwrap();
    let analysis = playback()
        .audio()
        .decode_audio(&session, FrameId(1))
        .unwrap()
        .analysis();
    let page = analysis.region_page(Some(0), Some(576), 0, 4);
    assert_eq!(page.indices, [1]);
    let region = &analysis.probe.as_ref().unwrap().regions[1];
    let window = page.window.unwrap();
    let side = &window.current.sources[0];
    assert_eq!(side.frame_id, FrameId(1));
    assert_eq!(side.bits, 501 * 8 - 59..501 * 8);
    assert_eq!(window.current.sources[1..], region.sources);
    // An all-zero history is still a measured contribution.
    let history = window.previous.unwrap();
    assert_eq!(history.value, 0.0);
    assert!(history.sources.iter().any(|s| s.frame_id == FrameId(0)));
    let sources: Vec<_> = region
        .sources
        .iter()
        .map(|s| (s.frame_id.0, s.bits.clone()))
        .collect();
    let data = 501 * 8;
    assert_eq!(
        sources,
        [
            (0, 479 * 8..480 * 8),
            (1, data..data + 3),
            (1, data + 8..data + 13),
            (1, data + 13..data + 23),
        ]
    );
    assert!(
        region
            .fields
            .contains(&("Reused scalefactors", "16 bits".into()))
    );

    // The following frame initially depends on both granules. Bits
    // inherited from gr0 already belong to its two physical fragments.
    let next = playback()
        .audio()
        .decode_audio(&session, FrameId(2))
        .unwrap()
        .analysis();
    let previous = |sample| {
        next.region_page(Some(0), Some(sample), 0, 1)
            .window
            .unwrap()
            .previous
            .unwrap()
            .sources
    };
    let prefix: Vec<_> = previous(479)
        .iter()
        .map(|s| (s.frame_id.0, s.bits.clone()))
        .collect();
    assert_eq!(
        prefix,
        [
            (1, data - 59..data),
            (1, data + 13..data + 23),
            (1, data - 118..data - 59),
            (0, 479 * 8..480 * 8),
            (1, data..data + 13),
        ]
    );
    // Once gr0 drops out, all three reused fragments of gr1 are needed.
    assert_eq!(previous(480), window.current.sources);
}

#[test]
fn packet_boundaries_preserve_pcm_reservoir_provenance_and_deep_syntax() {
    use analyzer_core::export::ExportRange;

    let movie = open(MOVIE);
    let ids = track(&movie, 1);
    let [flv, pcap] = packetized_mp3(&movie, &ids);
    let mut reference = playback().audio();
    let mut found_borrowed_tag = false;
    for (n, &original) in ids.iter().enumerate() {
        let expected = reference.decode_audio(&movie, original).unwrap();
        for (s, count) in [(&flv, 1), (&pcap, 3)] {
            assert_eq!(s.frames.len(), ids.len());
            let frame = &s.frames[n];
            let ranges = s.sample_ranges(frame);
            assert_eq!(ranges.len(), count);
            assert_eq!(s.sample_byte_len(frame), 288);
            let sample = s.presentation().sample_for_record(frame.id).unwrap();
            assert!(
                s.sample_spans(sample.id)
                    .map(|span| span.range)
                    .eq(ranges.iter().cloned())
            );
            assert_eq!(s.audio_properties(frame.id).unwrap().bit_rate, Some(96_000));
            let got = playback().audio().decode_audio(s, frame.id).unwrap();
            assert!(
                got.samples == expected.samples,
                "frame {n} in {}",
                s.format.short_label()
            );
            let probe = got.probe.unwrap();
            for origin in probe
                .sources
                .iter()
                .chain(probe.regions.iter().flat_map(|r| &r.sources))
                .chain(probe.windows.iter().flat_map(|w| {
                    w.current
                        .sources
                        .iter()
                        .chain(w.previous.iter().flat_map(|p| p.sources.iter()))
                }))
            {
                let source = s.frame(origin.frame_id).unwrap();
                assert!(
                    s.sample_ranges(source)
                        .iter()
                        .any(|range| range.start as u64 * 8 <= origin.bits.start
                            && origin.bits.end <= range.end as u64 * 8)
                );
            }
            if count == 1
                && n.is_multiple_of(2)
                && probe.sources.iter().any(|part| part.frame_id != frame.id)
            {
                let cut = ExportRange {
                    start_frame: n,
                    end_frame: ids.len() - 1,
                    snap_to_gop_idr: false,
                };
                assert!(s.export_plan(cut).is_err());
                found_borrowed_tag = true;
            }
            if n != 7 {
                continue;
            }
            let unit = &s.sub_units[frame.sub_units[0].0 as usize];
            let read = playback().unit_inspector(s, unit.id).unwrap();
            let anchor = if count == 1 {
                EntityAnchor::Frame(frame.id)
            } else {
                EntityAnchor::SubUnit(unit.id)
            };
            let stack = s.resolve_lineage(anchor);
            let view = inspect_lineage_node(s, stack.active_node().unwrap()).unwrap();
            let region = view.region_for_unit(s, unit.id).unwrap();
            let page = read(s, unit, None, &mut || false).unwrap();
            let expanded = view.with_unit_page(s, region, page).unwrap();
            assert!(expanded.unit_loaded(unit.id));
            assert_eq!(expanded.tree.attachments.len(), 1);
            assert_eq!(expanded.raw_bytes, view.raw_bytes);
        }
    }
    assert!(found_borrowed_tag);
}

#[test]
fn mp3_seek_reports_the_unreadable_reservoir_frame() {
    let mut session = open(MOVIE);
    let ids = track(&session, 1);
    let prior = ids[5];
    session.frames[prior.0 as usize].payload_range.end = session.source.len() + 1;
    let Err(DecodeError::DecoderFailed(error)) = playback().audio().decode_audio(&session, ids[6])
    else {
        panic!("the reservoir requires the unreadable packet")
    };
    assert_eq!(error.frame_id(), prior);
    assert_eq!(error.stage(), "mp3.preroll");
    assert!(yams_diagnostics::find_source::<analyzer_core::AnalyzerError>(&error).is_some());
}

#[test]
fn cancelled_warmup_and_damaged_samples_never_reuse_output() {
    let s = open(MOVIE);
    for source_id in [1, 2] {
        let ids = track(&s, source_id);
        let mut worker = playback().audio();
        let first = worker.decode_audio(&s, ids[1]).unwrap();
        let mut calls = 0;
        assert!(matches!(
            worker.decode_request(&s, ids[8], AudioPurpose::Analysis, &mut || {
                calls += 1;
                calls >= 3
            }),
            Err(DecodeError::Cancelled)
        ));
        assert_eq!(worker.decode_audio(&s, ids[1]).unwrap(), first);
        let frame = s.frame(ids[6]).unwrap();
        let mut bytes = MOVIE.to_vec();
        let range = frame.payload_range.clone();
        // Break the sync or CRC without changing the MP4 sample table.
        let bad = if source_id == 1 {
            range.start
        } else {
            range.end - 1
        };
        bytes[bad] ^= 0x40;
        let damaged = open(bytes.clone());
        let target = damaged
            .frames
            .iter()
            .find(|f| f.payload_range == range)
            .unwrap();
        assert!(worker.decode_audio(&damaged, target.id).is_err());
        let stack = damaged.resolve_lineage(EntityAnchor::Frame(target.id));
        let view = inspect_lineage_node(&damaged, stack.active_node().unwrap()).unwrap();
        assert_eq!(view.raw_bytes, &bytes[range]);
        assert!(!view.tree.nodes.is_empty());
        assert_eq!(damaged.tracks.len(), 3);
        let sibling = track(&damaged, 3 - source_id);
        assert!(worker.decode_audio(&damaged, sibling[4]).is_ok());
        assert_eq!(worker.decode_audio(&s, ids[1]).unwrap(), first);
    }
}

/// Run with YAMS_AUDIO_MOVIE pointing to bbb_sunflower_1080p_30fps_stereo_abl.mp4.
/// The reference decoder reads the original container. Rewrapping the MPEG
/// audio as a file can silently consume its Info frame and change the count.
#[test]
#[ignore = "requires the original issue 162 movie and FFmpeg"]
fn original_movie_matches_a_separate_decoder_on_both_complete_tracks() {
    let path = std::env::var_os("YAMS_AUDIO_MOVIE").expect("set YAMS_AUDIO_MOVIE");
    let s = Inputs::open_file(&path).unwrap();
    let mut worker = playback().audio();
    for (track_id, total, count, layout) in [
        (2, 26_425, 1152, ChannelLayout::stereo()),
        (3, 19_817, 1536, ChannelLayout::surround_5_1()),
    ] {
        let ids = track(&s, track_id);
        assert_eq!(ids.len(), total);
        let mut reference = Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-drc_scale", "0", "-i"])
            .arg(&path)
            .args(["-map", &format!("0:a:{}", track_id - 2), "-f", "f32le", "-"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = reference.stdout.take().unwrap();
        let mut buffer = vec![0u8; 4 * layout.len() * count];
        let mut power = vec![0f64; layout.len()];
        let mut noise = vec![0f64; layout.len()];
        let mut max_error = 0.0f32;
        let mut peak = 0f32;
        for (n, &id) in ids.iter().enumerate() {
            let chunk = worker
                .decode_request(&s, id, AudioPurpose::Pcm, &mut || false)
                .unwrap_or_else(|e| panic!("track {track_id}, packet {n}, id {id:?} · {e:?}"));
            assert_eq!(chunk.sample_rate, 48000);
            assert_eq!(chunk.layout, layout);
            assert_eq!(chunk.samples.len(), buffer.len() / 4);
            assert!(chunk.probe.is_none());
            stdout.read_exact(&mut buffer).unwrap();
            for (index, (&value, bytes)) in chunk
                .samples
                .iter()
                .zip(buffer.as_chunks::<4>().0)
                .enumerate()
            {
                let expected = f32::from_le_bytes(*bytes);
                let error = value - expected;
                let ch = index % layout.len();
                power[ch] += f64::from(expected).powi(2);
                noise[ch] += f64::from(error).powi(2);
                max_error = max_error.max(error.abs());
                peak = peak.max(value.abs());
            }
            if n % 487 == 0 || n == 14616 || n + 1 == total {
                let fresh = playback().audio().decode_audio(&s, id).unwrap();
                assert!(
                    fresh.samples == chunk.samples,
                    "independent seek {track_id}/{n}"
                );
                let evidence = fresh.probe.unwrap();
                if track_id == 2 && n == 14616 {
                    assert_eq!(evidence.sources.len(), 3);
                    assert_eq!(evidence.sources[0].frame_id, ids[n - 2]);
                    assert_eq!(evidence.sources[1].frame_id, ids[n - 1]);
                    assert_eq!(evidence.sources[2].frame_id, id);
                    assert_eq!(
                        evidence
                            .sources
                            .iter()
                            .map(|s| s.bits.end - s.bits.start)
                            .collect::<Vec<_>>(),
                        [8, 3552, 128]
                    );
                }
                if track_id == 3 {
                    assert!(
                        evidence
                            .fields
                            .iter()
                            .any(|&(key, ref value)| key == "Declared bit rate"
                                && value == "32 kb/s")
                    );
                    assert!(evidence.fields.iter().any(|&(key, ref value)| key
                        == "Syncframe bit rate"
                        && value == "320 kb/s"));
                }
            }
        }
        assert_eq!(stdout.read(&mut [0]).unwrap(), 0);
        assert!(reference.wait().unwrap().success());
        let snr = power
            .iter()
            .zip(noise)
            .map(|(p, n)| 10. * (p / n).log10())
            .collect::<Vec<_>>();
        eprintln!(
            "track {track_id}, {total} frames, {} samples/channel, peak {peak}, max error {max_error}, channel SNR {snr:?}",
            total * count
        );
        assert!(
            snr.iter()
                .all(|&v| v > if track_id == 2 { 95. } else { 25. })
        );
        if track_id == 2 {
            assert!(max_error < 0.00001);
        } else {
            assert!(peak > 1.);
        }
        for &id in &[ids[0], ids[14616], *ids.last().unwrap()] {
            let window =
                analyze_audio_context(playback().audio(), &s, id, 1, &AtomicBool::new(false))
                    .unwrap();
            assert_eq!(window.skipped, 0);
            assert_eq!(window.pcm.layout, layout);
            assert_eq!(window.samples(), 48_000);
            assert!(window.span(id).is_some());
        }
    }
}

fn element(id: &[u8], body: &[u8]) -> Vec<u8> {
    assert!(body.len() < 16383);
    let size = (0x4000 | body.len() as u16).to_be_bytes();
    [id, &size, body].concat()
}

fn eac3_recording<'a>(
    segment_ns: u32,
    multiplier: f32,
    frames: impl IntoIterator<Item = (u8, &'a [u8])>,
) -> AnalysisSession {
    let mut bytes = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\x18\x53\x80\x67\xff".to_vec();
    bytes.extend(element(
        b"\x15\x49\xa9\x66",
        &element(b"\x2a\xd7\xb1", &segment_ns.to_be_bytes()),
    ));
    let mut entry = b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x02\x86\x86A_EAC3".to_vec();
    entry.extend(element(b"\x23\x31\x4f", &multiplier.to_be_bytes()));
    bytes.extend(element(b"\x16\x54\xae\x6b", &element(&[0xae], &entry)));
    bytes.extend(b"\x1f\x43\xb6\x75\xff\xe7\x81\0");
    for (tick, payload) in frames {
        let mut packet = vec![0x81, 0, tick, 0x80];
        packet.extend_from_slice(payload);
        bytes.extend(element(&[0xa3], &packet));
    }
    Inputs::from_bytes("ticks.mka", bytes.into(), None).unwrap()
}

#[test]
fn coarse_matroska_ticks_preserve_pcm_without_concealing_a_missing_packet() {
    use analyzer_runtime::context::decode_audio_interval;
    let source = open(MOVIE);
    let ids = track(&source, 3);
    let recording = |segment_ns: u32, multiplier: f32, times: &[u8]| {
        let frames = ids.iter().zip(times).map(|(&id, &tick)| {
            (
                tick,
                &MOVIE[source.frame(id).unwrap().payload_range.clone()],
            )
        });
        eac3_recording(segment_ns, multiplier, frames)
    };
    let pcm = |s: &AnalysisSession| {
        decode_audio_interval(
            playback().audio(),
            s,
            FrameId(1),
            0..96_000,
            &AtomicBool::new(false),
        )
    };
    let exact = recording(1_000_000, 1., &[0, 32, 64]);
    let expected = pcm(&exact).unwrap();
    assert_eq!(expected.samples.len(), 3 * 1536);
    for (segment, multiplier) in [(3_000_000, 1.), (1_000_000, 3.), (6_000_000, 0.5)] {
        let s = recording(segment, multiplier, &[0, 11, 21]);
        assert_eq!(s.frame_time(FrameId(2)).unwrap().micros(), 63_000);
        assert_eq!(s.timestamp_resolution_us(FrameId(1)), Some(3000));
        assert!(pcm(&s).unwrap().samples == expected.samples);
        let cold = playback().audio().decode_audio(&s, FrameId(2)).unwrap();
        assert!(cold.samples == expected.samples[3072..]);
        let gap = recording(segment, multiplier, &[0, 11, 32]);
        let error = playback()
            .audio()
            .decode_audio(&gap, FrameId(2))
            .unwrap_err();
        assert_eq!(
            yams_diagnostics::DiagnosticReport::capture(&error).code(),
            "audio.missing_history"
        );
        assert!(pcm(&gap).is_err());
    }

    // A gap might have swallowed a transient announcement. Once the
    // previous three six-block packets are contiguous it is out of range.
    let gap = recording(1_000_000, 1., &[0, 64, 96, 128, 160]);
    for index in 1..=3 {
        let error = playback()
            .audio()
            .decode_audio(&gap, FrameId(index))
            .unwrap_err();
        assert_eq!(
            yams_diagnostics::DiagnosticReport::capture(&error).code(),
            "audio.missing_history"
        );
    }
    let continuous = recording(1_000_000, 1., &[0, 32, 64, 96, 128]);
    let seek = |s: &AnalysisSession| playback().audio().decode_audio(s, FrameId(4)).unwrap();
    assert_eq!(seek(&gap).samples, seek(&continuous).samples);
}

// Three 32 ms groups, each with two independent mono tones and one dependent
// frame per programme. FFmpeg 48 kHz E-AC-3 sources, repacketized with an
// explicit channel map and updated CRCs. Programme 0 adds a silent top center.
// Programme 1 uses the first 250 Hz syncframe from audio.mp4 and adds a
// 610/786 Hz rear pair. Both dependents use ID 0 within their own programme.
const PROGRAMMES: &[u8] = include_bytes!("../../decode/tests/programs.eac3");

#[test]
fn eac3_programme_switch_and_seek_preserve_only_the_selected_history() {
    let s = Inputs::from_bytes("programs.eac3", Bytes::from_static(PROGRAMMES), None).unwrap();
    let ids = [FrameId(0), FrameId(1), FrameId(2)];
    assert_eq!(s.frames.len(), ids.len());
    for id in ids {
        assert_eq!(s.audio_duration_us(id), Some(32_000));
    }
    let mut cursor = playback().audio();
    let primary = cursor.decode_audio(&s, ids[0]).unwrap();
    assert_eq!(primary.layout, ChannelLayout::mono());
    cursor.select_program(Some(AudioProgram::Independent(1)));
    let alternate = cursor.decode_audio(&s, ids[1]).unwrap();
    assert_eq!(alternate.layout, primary.layout);
    assert_ne!(alternate.samples, primary.samples);
    cursor.select_program(None);
    assert_eq!(
        cursor.decode_audio(&s, ids[0]).unwrap().samples,
        primary.samples
    );
    assert_eq!(
        cursor.decode_audio(&s, ids[1]).unwrap().samples,
        cursor.fresh().decode_audio(&s, ids[1]).unwrap().samples
    );

    cursor.select_program(Some(AudioProgram::Complete(0)));
    let front = cursor.decode_audio(&s, ids[1]).unwrap();
    assert_eq!(
        front.layout.speakers(),
        &[Speaker::FrontCenter, Speaker::TopCenter]
    );
    cursor.select_program(Some(AudioProgram::Complete(1)));
    let mut linear = Vec::new();
    for id in ids {
        let pcm = cursor
            .decode_request(&s, id, AudioPurpose::Pcm, &mut || false)
            .unwrap();
        assert_eq!(
            pcm.layout.speakers(),
            &[Speaker::FrontCenter, Speaker::BackLeft, Speaker::BackRight]
        );
        assert_eq!(pcm.samples.len(), 3 * 1536);
        if id == ids[1] {
            assert!(
                pcm.samples
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .map(|v| v[0])
                    .eq(alternate.samples.iter().copied())
            );
        }
        linear.extend(pcm.samples);
    }
    assert!(matches!(
        cursor.decode_request(&s, ids[1], AudioPurpose::Pcm, &mut || true),
        Err(DecodeError::Cancelled)
    ));
    for i in [1, 0, 2] {
        let pcm = cursor.decode_audio(&s, ids[i]).unwrap();
        assert_eq!(pcm.samples, linear[i * 4608..(i + 1) * 4608]);
    }
    let active = AtomicBool::new(false);
    let context = analyze_audio_context(cursor.fresh(), &s, ids[1], 1, &active).unwrap();
    assert_eq!(context.pcm.samples, linear);
    assert!(context.pcm.gaps.is_empty());
    assert_eq!(context.spans.len(), 3);
    let clip = decode_audio_interval(cursor.fresh(), &s, ids[1], 32_000..96_000, &active).unwrap();
    assert_eq!(clip.samples, linear[4608..]);
    cursor.select_program(Some(AudioProgram::Independent(2)));
    assert!(matches!(
        cursor.decode_audio(&s, ids[1]),
        Err(DecodeError::UnsupportedTrack(_))
    ));
    cursor.select_program(None);
    assert_eq!(
        cursor.decode_audio(&s, ids[0]).unwrap().samples,
        primary.samples
    );
}

#[test]
fn eac3_packet_expansion_reaches_every_programme_and_matches_sample_evidence() {
    let s = Inputs::from_bytes("programs.eac3", Bytes::from_static(PROGRAMMES), None).unwrap();
    let id = FrameId(1);
    let unit_id = s.frame(id).unwrap().sub_units[0];
    let unit = s.sub_unit(unit_id).unwrap();
    let read = playback().unit_inspector(&s, unit_id).unwrap();
    let mut polls = 0;
    let stopped = read(&s, unit, None, &mut || {
        polls += 1;
        polls == 3
    });
    assert_eq!(
        yams_diagnostics::DiagnosticReport::capture(&stopped.unwrap_err()).code(),
        "audio.cancelled"
    );
    let stack = s.resolve_lineage(EntityAnchor::SubUnit(unit_id));
    let initial = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
    let region = initial.region_for_unit(&s, unit_id).unwrap();
    let page = read(&s, unit, None, &mut || false).unwrap();
    let expanded = initial.with_unit_page(&s, region, page).unwrap();
    assert_eq!(expanded.raw_bytes, initial.raw_bytes);
    assert!(expanded.unit_error(unit_id).is_none());
    assert!(!expanded.tree.output_budget_exhausted);
    let mut cursor = playback().audio();
    for (programme, frames) in [(0, &[0, 1][..]), (1, &[2, 3, 3][..])] {
        cursor.select_program(Some(AudioProgram::Complete(programme)));
        let analysis = cursor.decode_audio(&s, id).unwrap().analysis();
        let probe = analysis.probe.as_ref().unwrap();
        let cold = cursor
            .fresh()
            .decode_audio(&s, FrameId(0))
            .unwrap()
            .analysis();
        for (channel, frame) in frames.iter().enumerate() {
            let first = cold
                .region_page(Some(channel), Some(0), 0, 1)
                .window
                .unwrap();
            assert!(first.previous.is_none());
            let last = cold.region_page(Some(channel), Some(1535), 0, 1);
            let mut prior = cold.probe.as_ref().unwrap().regions[last.indices[0]]
                .sources
                .clone();
            for block in 0..6 {
                let path = format!("substreams.frame[{frame}].syncframe.body.bits.audblk[{block}]");
                let node = expanded.tree.find_by_path(&path).unwrap();
                let base = unit.byte_range.start as u64 * 8;
                let bits =
                    base + node.span.start.to_wire_bits()..base + node.span.end.to_wire_bits();
                let selected = analysis.region_page(Some(channel), Some(block * 256), 0, 16);
                assert!(!selected.indices.is_empty());
                assert!(selected.next_cursor.is_none());
                let window = selected.window.unwrap();
                assert_eq!(window.channel, channel);
                assert_eq!(window.first_sample, block * 256);
                let previous = window.previous.unwrap();
                assert_eq!(previous.sources.as_ref(), prior);
                assert_eq!(
                    (window.current.value + previous.value) as f32,
                    analysis.sample(channel, block * 256).unwrap()
                );
                prior = window.current.sources.to_vec();
                for index in selected.indices {
                    assert_eq!(probe.regions[index].sources, prior);
                    let [origin] = probe.regions[index].sources.as_slice() else {
                        panic!("expected a single physical source for {path}");
                    };
                    assert_eq!(origin.frame_id, id);
                    assert_eq!(origin.bits, bits);
                }
            }
        }
    }
}

fn replace_with_silent_center(independent: &[u8]) -> Vec<u8> {
    // Remap the first silent dependent from Ts to C (chanmap 0x4000) and
    // use its independently computed CRC. Both syncframes remain required.
    let mut dependent = PROGRAMMES[384..512].to_vec();
    dependent[6..8].copy_from_slice(&[0xd4, 0]);
    dependent[126..].copy_from_slice(&[0x15, 0x17]);
    [independent, &dependent].concat()
}

#[test]
fn eac3_replaced_speaker_excludes_the_original_blocks_even_after_seek() {
    let group = replace_with_silent_center(&PROGRAMMES[..384]);
    let s = Inputs::from_bytes("replace.eac3", group.repeat(3).into(), None).unwrap();
    let mut cursor = playback().audio();
    let id = FrameId(1);
    let tone = cursor.decode_audio(&s, id).unwrap();
    assert!(tone.samples.iter().any(|v| v.abs() > 0.01));
    cursor.select_program(Some(AudioProgram::Complete(0)));
    let rendered = cursor.decode_audio(&s, id).unwrap();
    assert_eq!(rendered.layout, ChannelLayout::mono());
    assert!(rendered.samples.iter().all(|v| v.abs() < 1e-6));
    let analysis = rendered.analysis();
    let probe = analysis.probe.as_ref().unwrap();
    assert_eq!(
        probe.sources,
        [analyzer_playback::AudioOrigin {
            frame_id: id,
            bits: 7168..8192
        }]
    );
    // Page through a single sample rather than the unfiltered probe.
    let first = analysis.region_page(Some(0), Some(512), 0, 1);
    let second = analysis.region_page(Some(0), Some(512), first.next_cursor.unwrap(), 1);
    assert_eq!(first.indices.len(), 1);
    assert_eq!(second.indices.len(), 1);
    assert_ne!(first.indices, second.indices);
    assert!(second.next_cursor.is_none());
    assert_eq!(first.window, second.window);
    let quiet = first.window.unwrap();
    let previous = quiet.previous.unwrap();
    assert_eq!(
        (quiet.current.value + previous.value) as f32,
        analysis.sample(0, 512).unwrap()
    );
    assert!(previous.sources[0].bits.start >= 7168);
    assert_eq!(
        previous.sources[0].bits.end,
        quiet.current.sources[0].bits.start
    );
    for index in first.indices.into_iter().chain(second.indices) {
        assert_eq!(
            probe.regions[index].sources,
            [analyzer_playback::AudioOrigin {
                frame_id: id,
                bits: 7651..7753
            }]
        );
    }
}

#[test]
fn eac3_replaced_speaker_never_inherits_an_independent_transient() {
    use analyzer_playback::AudioWindowKind;
    let independent = include_bytes!("../../decode/tests/transient.eac3");
    let group = replace_with_silent_center(independent);
    let s = Inputs::from_bytes("override.eac3", group.repeat(3).into(), None).unwrap();
    let id = FrameId(2);
    let mut cursor = playback().audio();
    let tone = cursor.decode_audio(&s, id).unwrap().analysis();
    let page = tone.region_page(Some(0), Some(428), 0, 32);
    assert_eq!(page.window.unwrap().kind, AudioWindowKind::TimeScaling);
    assert_ne!(tone.sample(0, 428), Some(0.));
    cursor.select_program(Some(AudioProgram::Complete(0)));
    let rendered = cursor.decode_audio(&s, id).unwrap();
    assert!(rendered.samples.iter().all(|v| v.abs() < 1e-6));
    let analysis = rendered.analysis();
    let probe = analysis.probe.as_ref().unwrap();
    assert!(!probe.synthesis.unwrap().transform.contains("transient"));
    assert!(!probe.windows.is_empty());
    for w in &probe.windows {
        assert_eq!(w.kind, AudioWindowKind::OverlapAdd);
        for origin in w
            .previous
            .iter()
            .chain([&w.current])
            .flat_map(|t| t.sources.iter())
        {
            let start = u64::from(origin.frame_id.0) * (group.len() * 8) as u64;
            assert!(origin.bits.start >= start + (independent.len() * 8) as u64);
            assert!(origin.bits.end <= start + (group.len() * 8) as u64);
        }
    }
}

#[test]
fn eac3_hybrid_windows_locate_the_first_block_even_after_pcm_only_preroll() {
    use analyzer_playback::{AudioChannels, AudioOrigin};
    // One independent mono frame. The six-block vectors are coded only in
    // block 0. The other five blocks each contain four control bits.
    const FRAME: [u8; 80] = [
        0x0b, 0x77, 0x00, 0x27, 0x32, 0x87, 0xc1, 0x08, 0x00, 0x09, 0x10, 0x00, 0x4b, 0xe7, 0xcf,
        0x9f, 0x3e, 0x7c, 0xf9, 0xf3, 0xe7, 0xcf, 0x9f, 0x3e, 0x7c, 0xf9, 0xf3, 0xe7, 0xcf, 0x9f,
        0x3e, 0x7c, 0xf9, 0xf0, 0x00, 0x33, 0x25, 0x8f, 0x95, 0x71, 0xbf, 0x04, 0x87, 0x53, 0x61,
        0x3b, 0x67, 0x9f, 0x11, 0x50, 0xb7, 0x46, 0x75, 0x43, 0xc6, 0x75, 0x43, 0xc6, 0x75, 0x47,
        0x27, 0x27, 0x27, 0x27, 0x27, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0xe9, 0xa2,
    ];
    let session = Inputs::from_bytes("hybrid.eac3", FRAME.repeat(3).into(), None).unwrap();
    let mut cursor = playback().audio();
    let id = FrameId(1);
    let analysis = cursor.decode_audio(&session, id).unwrap().analysis();
    let probe = analysis.probe.as_ref().unwrap();
    let at = |frame_id, bits| AudioOrigin { frame_id, bits };
    let selection = at(id, 716..717);
    let payload = at(id, 912..1165);
    let last = probe
        .regions
        .iter()
        .find(|r| {
            r.channels == AudioChannels::Output(0)
                && r.samples.contains(&1312)
                && r.series.iter().any(|s| s.unit == "HEBAP")
        })
        .unwrap();
    assert_eq!(last.sources, [selection.clone(), payload.clone()]);
    let allocation = last.series.iter().find(|s| s.unit == "HEBAP").unwrap();
    assert_eq!(
        allocation.values,
        [[4.; 28].as_slice(), &[2.; 21], &[1.; 24]].concat()
    );
    let first = &probe.windows[0];
    assert_eq!(
        first.current.sources.as_ref(),
        [selection.clone(), at(id, 728..1165)]
    );
    assert_eq!(
        first.previous.as_ref().unwrap().sources.as_ref(),
        [
            at(FrameId(0), 76..77),
            at(FrameId(0), 272..525),
            at(FrameId(0), 541..545)
        ]
    );
    let page = analysis.region_page(Some(0), Some(1312), 0, 16);
    let window = page.window.unwrap();
    assert_eq!(window.first_sample, 1280);
    assert_eq!(
        window.current.sources.as_ref(),
        [selection.clone(), payload.clone(), at(id, 1181..1185)]
    );
    let previous = window.previous.unwrap();
    assert_eq!(
        previous.sources.as_ref(),
        [selection, payload, at(id, 1177..1181)]
    );
    // The page checks the sum against the native PCM before publishing a
    // window. Also check it against AudioToolbox's aligned 16-bit sample.
    let measured = window.current.value + previous.value;
    assert!((measured - 328. / 32768.).abs() < 0.000021);
    let cold = cursor
        .decode_audio(&session, FrameId(0))
        .unwrap()
        .analysis();
    assert!(cold.probe.unwrap().windows[0].previous.is_none());
    assert_eq!(
        cursor
            .decode_audio(&session, id)
            .unwrap()
            .analysis()
            .probe
            .as_ref()
            .unwrap()
            .windows,
        probe.windows
    );
}

#[test]
fn eac3_short_packets_keep_the_furthest_announcement_only_while_audible() {
    use analyzer_playback::{AudioOrigin, AudioWindowKind};
    // Independently packed one-block D45 frames. SNR 1023, first
    // mantissa 0x5000, 72 zero mantissas and a syncframe CRC. Both
    // have the same spectrum. The second signals location 4092, len 104.
    let frame = |prefix: &[u8], crc: [u8; 2]| {
        let mut bytes = [0; 184];
        bytes[..prefix.len()].copy_from_slice(prefix);
        bytes[182..].copy_from_slice(&crc);
        bytes
    };
    let dry = frame(
        &[
            0x0b, 0x77, 0, 0x5b, 0x02, 0x87, 0xc4, 0x7f, 0x6f, 0xfc, 0, 0x23, 0xe7, 0xcf, 0x9f,
            0x3e, 0x7c, 0x65, 0xbd, 0x85,
        ],
        [0x63, 0x12],
    );
    let event = frame(
        &[
            0x0b, 0x77, 0, 0x5b, 0x02, 0x87, 0xc4, 0x7f, 0x6f, 0xff, 0xff, 0xb4, 0, 0x08, 0xf9,
            0xf3, 0xe7, 0xcf, 0x9f, 0x19, 0x6f, 0x61, 0x40,
        ],
        [0xd8, 0x78],
    );
    let mut bytes = dry.repeat(19);
    bytes[dry.len()..dry.len() * 2].copy_from_slice(&event);
    let s = Inputs::from_bytes("short.eac3", bytes.into(), None).unwrap();
    let control = Inputs::from_bytes("dry.eac3", dry.repeat(19).into(), None).unwrap();

    // Skip a block after record 0. The first packet after the gap
    // announces a correction whose last 252 samples fall in record 17.
    let gap = eac3_recording(
        1_000_000,
        1.,
        (0..19).map(|i| {
            let tick = if i == 0 { 0 } else { ((i + 1) * 16 + 1) / 3 };
            let packet = if i == 1 { &event } else { &dry };
            (tick as u8, packet.as_slice())
        }),
    );
    let err = playback()
        .audio()
        .decode_audio(&gap, FrameId(16))
        .unwrap_err();
    assert_eq!(
        yams_diagnostics::DiagnosticReport::capture(&err).code(),
        "audio.missing_history"
    );
    let signal = AudioOrigin {
        frame_id: FrameId(1),
        bits: 184 * 8 + 78..184 * 8 + 97,
    };
    let mut cursor = playback().audio();
    for i in 0..19 {
        let id = FrameId(i);
        let hot = cursor.decode_audio(&s, id).unwrap();
        if i < 17 {
            continue;
        }
        let seek = cursor.fresh().decode_audio(&s, id).unwrap();
        let original = cursor.fresh().decode_audio(&control, id).unwrap();
        assert_eq!(hot.samples, seek.samples);
        assert_eq!(seek.samples != original.samples, i == 17);
        let after_gap = cursor.fresh().decode_audio(&gap, id).unwrap();
        assert_eq!(after_gap.samples, hot.samples);
        let analysis = seek.analysis();
        assert_eq!(hot.analysis().probe, analysis.probe);
        for sample in [0, 251, 252, 255] {
            let w = analysis
                .region_page(Some(0), Some(sample), 0, 32)
                .window
                .unwrap();
            let corrected = i == 17 && sample < 252;
            assert_eq!(w.kind == AudioWindowKind::TimeScaling, corrected);
            assert_eq!(w.current.sources.contains(&signal), corrected);
        }
    }
}

#[test]
fn eac3_preroll_rejects_only_selected_route_conflicts_before_older_errors() {
    // A second dependent with substream ID 1 and a matching CRC claims
    // the same top centre as dependent 0. Inventory still includes both.
    let mut duplicate = PROGRAMMES[384..512].to_vec();
    duplicate[2] = 0x48;
    duplicate[126..].copy_from_slice(&[0xfa, 0x7b]);
    let mut bytes = [&PROGRAMMES[..512], &duplicate].concat().repeat(3);
    let mut s = Inputs::from_bytes("routes.eac3", bytes.clone().into(), None).unwrap();
    let mut cursor = playback().audio();
    let id = FrameId(2);
    assert_eq!(
        cursor.decode_audio(&s, id).unwrap().layout,
        ChannelLayout::mono()
    );
    bytes[383] ^= 1;
    s.source = analyzer_core::ByteSource::from_bytes("routes.eac3", bytes.into());
    for (selection, code, frame) in [
        (AudioProgram::Complete(0), "eac3.conflicting_channel", 1),
        (AudioProgram::Independent(0), "ac3.crc", 0),
    ] {
        let mut decoder = cursor.fresh();
        decoder.select_program(Some(selection));
        let error = decoder.decode_audio(&s, id).unwrap_err();
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert_eq!(report.code(), code, "{report}");
        assert!(
            report.to_string().contains(&format!("frame_id={frame}")),
            "{report}"
        );
    }
}

#[test]
fn eac3_preroll_stops_at_the_nearest_invalid_crc() {
    // Index intact frames first so the decoder sees the CRC failures
    // independently of the elementary reader's damaged-frame flags.
    let packet = include_bytes!("../../decode/tests/transient.eac3");
    let mut bytes = packet.repeat(3);
    let mut s = Inputs::from_bytes("order.eac3", bytes.clone().into(), None).unwrap();
    for frame in bytes.chunks_exact_mut(packet.len()).take(2) {
        *frame.last_mut().unwrap() ^= 1;
    }
    s.source = analyzer_core::ByteSource::from_bytes("order.eac3", bytes.into());
    let error = playback().audio().decode_audio(&s, FrameId(2)).unwrap_err();
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "ac3.crc", "{report}");
    assert!(report.to_string().contains("frame_id=1"), "{report}");
}

#[test]
fn eac3_pre_noise_reports_the_last_mix_after_seek_or_cancelled_preroll() {
    use analyzer_playback::{AudioChannels, AudioOrigin};
    // Independent mono AHT at SNR 136, transprocloc 544 and length 104.
    // Programme time 2176 starts a correction at sample 152 in the
    // following frame, with a 536-sample delay. Repeat the same coded
    // spectrum so pre-roll and sequential decoding have identical input.
    const FRAME: [u8; 80] = *include_bytes!("../../decode/tests/transient.eac3");
    let session = Inputs::from_bytes("transient.eac3", FRAME.repeat(5).into(), None).unwrap();
    let mut cursor = playback().audio();
    let request = FrameId(2);
    let linear: Vec<_> = (0..5)
        .map(|index| {
            cursor
                .decode_request(&session, FrameId(index), AudioPurpose::Pcm, &mut || false)
                .unwrap()
                .samples
        })
        .collect();
    let mut steps = 0;
    let interrupted = cursor.decode_request(&session, request, AudioPurpose::Analysis, &mut || {
        steps += 1;
        steps == 5
    });
    assert!(matches!(interrupted, Err(DecodeError::Cancelled)));
    for index in [2, 3, 0, 4, 1, 2] {
        let output = cursor.decode_audio(&session, FrameId(index)).unwrap();
        assert_eq!(output.samples, linear[index as usize]);
    }
    let analysis = cursor
        .fresh()
        .decode_audio(&session, request)
        .unwrap()
        .analysis();
    let probe = analysis.probe.as_ref().unwrap();
    let signal = AudioOrigin {
        frame_id: FrameId(1),
        bits: 727..746,
    };
    let payload = AudioOrigin {
        frame_id: FrameId(1),
        bits: 931..1184,
    };
    for sample in 0..1536 {
        // A page exposes a window only if its terms add up to output PCM.
        let page = analysis.region_page(Some(0), Some(sample), 0, 32);
        let window = page.window.unwrap();
        let corrected = (152..896).contains(&sample);
        assert_eq!(
            window.kind,
            if corrected {
                analyzer_playback::AudioWindowKind::TimeScaling
            } else {
                analyzer_playback::AudioWindowKind::OverlapAdd
            }
        );
        let evidence = page
            .indices
            .iter()
            .map(|&i| &probe.regions[i])
            .filter(|r| r.sources.contains(&signal))
            .collect::<Vec<_>>();
        assert_eq!(evidence.len(), usize::from(corrected));
        if !corrected {
            continue;
        }
        assert_eq!(evidence[0].channels, AudioChannels::Output(0));
        assert!(window.current.sources.contains(&signal));
        let earlier = window.previous.unwrap();
        if (408..768).contains(&sample) {
            assert_eq!(window.current.value, 0.);
            assert_eq!(
                window.current.sources.as_ref(),
                std::slice::from_ref(&signal)
            );
        }
        if sample == 428 {
            assert!(earlier.sources.contains(&payload));
            assert!(earlier.sources.iter().all(|s| s.frame_id == FrameId(1)));
            assert_eq!(earlier.sources.iter().filter(|s| **s == payload).count(), 1);
            assert!((earlier.value - (-147. / 32768.)).abs() < 2.1e-5);
        }
        if sample == 640 {
            assert!(earlier.sources.contains(&payload));
            assert!(earlier.sources.iter().any(|s| s.frame_id == request));
        }
    }

    // The largest location code reaches past a whole intervening packet.
    let mut far = FRAME;
    far[11..13].copy_from_slice(&[0xff, 0xda]);
    far[78..80].copy_from_slice(&[0xde, 0x0b]);
    let session = Inputs::from_bytes("far.eac3", far.repeat(5).into(), None).unwrap();
    let mut sequential = playback().audio();
    for index in 0..5 {
        let id = FrameId(index);
        let hot = sequential.decode_audio(&session, id).unwrap();
        let seek = sequential.fresh().decode_audio(&session, id).unwrap();
        assert_eq!(hot.samples, seek.samples);
        let a = seek.analysis();
        let page = a.region_page(Some(0), Some(700), 0, 32);
        if index >= 2 {
            let signal = AudioOrigin {
                frame_id: FrameId(index - 2),
                bits: 640 * u64::from(index - 2) + 87..640 * u64::from(index - 2) + 106,
            };
            assert!(page.window.unwrap().current.sources.contains(&signal));
        } else {
            assert!(page.window.is_some());
        }
    }
}

#[test]
fn eac3_enhanced_coupling_routes_reused_gains_to_their_own_output() {
    use analyzer_playback::{AudioChannels, AudioOrigin, AudioSharing};
    // The right channel updates its amplitudes in block 2, the left in
    // block 4. All six blocks share a 13..73 coupling strategy.
    const FRAME: [u8; 80] = [
        0x0b, 0x77, 0x00, 0x27, 0x34, 0x87, 0xc2, 0x1f, 0xa0, 0xfc, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x55, 0x3e, 0x99, 0xf2, 0xe1, 0x5d, 0x7c, 0x89, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x4f, 0x9f, 0x3e, 0x7c, 0xf9, 0x1f, 0x08, 0xf8, 0xcb, 0x70, 0x00,
        0x00, 0x00, 0x00, 0xa3, 0x6d, 0x80, 0xaa, 0x78, 0x00, 0x00, 0x00, 0x02, 0xc8, 0xdb, 0x60,
        0x2a, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x97, 0x0a,
    ];
    let session = Inputs::from_bytes("gains.eac3", FRAME.repeat(3).into(), None).unwrap();
    let mut cursor = playback().audio();
    let id = FrameId(1);
    let analysis = cursor.decode_audio(&session, id).unwrap().analysis();
    let probe = analysis.probe.as_ref().unwrap();
    let origin = |frame_id, bits| AudioOrigin { frame_id, bits };
    let shared = AudioChannels::routed([0, 1], AudioSharing::Coupling);
    for (output, words, code, scale) in [(0, 455..490, 12., 0.125), (1, 386..421, 17., 27. / 512.)]
    {
        let page = analysis.region_page(Some(output), Some(1312), 0, 16);
        assert!(page.next_cursor.is_none());
        let regions: Vec<_> = page.indices.iter().map(|&i| &probe.regions[i]).collect();
        assert!(regions.iter().any(|r| {
            r.channels == shared
                && r.series
                    .iter()
                    .any(|s| s.unit == "bin" && s.values == [19., 25., 31., 37., 49., 61., 73.])
        }));
        let selected: Vec<_> = regions
            .into_iter()
            .filter(|r| r.series.iter().any(|s| s.unit == "ecplamp"))
            .collect();
        let [region] = selected.as_slice() else {
            panic!("expected exactly one set of coupling amplitudes")
        };
        assert_eq!(region.channels, AudioChannels::Output(output));
        assert_eq!(region.series[0].values[0], code);
        assert_eq!(region.series[1].values[0], scale);
        assert_eq!(
            region.sources,
            [
                origin(id, 775..785),
                origin(id, 640 + words.start..640 + words.end)
            ]
        );
        let window = page.window.unwrap();
        assert_eq!(&window.current.sources[..2], region.sources);
        assert_eq!(window.current.sources[2], origin(id, 1140..1158));
        let first = analysis
            .region_page(Some(output), Some(0), 0, 16)
            .window
            .unwrap();
        assert_eq!(
            first.previous.unwrap().sources.as_ref(),
            [
                origin(FrameId(0), 135..145),
                origin(FrameId(0), words),
                origin(FrameId(0), 500..518)
            ]
        );
    }
}

#[test]
fn eac3_participation_moves_between_front_speakers_in_coded_order() {
    use analyzer_playback::{AudioChannels, AudioOrigin};
    // 3/0, coded L C R, zero SNR. The first three blocks signal D45
    // exponents for all four spectra and enhanced coupling in bins 37..73.
    // Masks 110, 011, 110 move the first participant. C always reuses its
    // 3 amplitudes. Newly joining channels get fresh 5-bit words.
    const FRAME: [u8; 128] = [
        0x0b, 0x77, 0x00, 0x3f, 0x36, 0x87, 0xc2, 0x1f, 0xbe, 0x3f, 0xff, 0xff, 0xc0, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x0e, 0x20, 0x02, 0x10, 0x88, 0x42, 0x00, 0x00, 0x00, 0x13, 0xe7,
        0xcf, 0x91, 0xf3, 0xe7, 0xc2, 0x3e, 0x7c, 0xf8, 0x47, 0xcf, 0x9f, 0x3e, 0x7c, 0xf8, 0xcb,
        0x70, 0x00, 0x02, 0xc8, 0x02, 0x10, 0x80, 0x00, 0x00, 0x01, 0x3e, 0x7c, 0xf9, 0x1f, 0x3e,
        0x7c, 0xf9, 0xf3, 0xe1, 0x1f, 0x3e, 0x7c, 0x23, 0xe7, 0xcf, 0x80, 0x00, 0x38, 0x80, 0x5a,
        0xd6, 0x00, 0x27, 0xcf, 0x9f, 0x23, 0xe7, 0xcf, 0x84, 0x7c, 0xf9, 0xf0, 0x8f, 0x9f, 0x3e,
        0x7c, 0xf9, 0xf0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x4a, 0xf3,
    ];
    let session = Inputs::from_bytes("moving.ec3", FRAME.repeat(2).into(), None).unwrap();
    let id = FrameId(1);
    let analysis = playback()
        .audio()
        .decode_audio(&session, id)
        .unwrap()
        .analysis();
    let probe = analysis.probe.as_ref().unwrap();
    for (block, expected) in [
        [Some((1, 170)), None, Some((2, 185))],
        [None, Some((8, 397)), Some((2, 185))],
        [Some((11, 592)), None, Some((2, 185))],
        [Some((11, 592)), None, Some((2, 185))],
    ]
    .into_iter()
    .enumerate()
    {
        for (channel, entry) in expected.into_iter().enumerate() {
            let page = analysis.region_page(Some(channel), Some(256 * block + 20), 0, 32);
            let regions = page
                .indices
                .iter()
                .map(|&i| &probe.regions[i])
                .filter(|r| r.series.iter().any(|s| s.unit == "ecplamp"))
                .collect::<Vec<_>>();
            let Some((code, start)) = entry else {
                assert!(regions.is_empty());
                continue;
            };
            let [region] = regions.as_slice() else {
                panic!("expected the active participant")
            };
            assert_eq!(region.channels, AudioChannels::Output(channel));
            assert_eq!(region.series[0].values, [code as f32; 3]);
            let words = AudioOrigin {
                frame_id: id,
                bits: 1024 + start..1024 + start + 15,
            };
            assert!(region.sources.contains(&words));
            let window = page.window.unwrap();
            if block > 0 && channel == 2 {
                assert!(window.current.sources.contains(&words));
            }
            if block == 0 && channel == 0 {
                let previous = window.previous.unwrap();
                assert!(previous.sources.contains(&AudioOrigin {
                    frame_id: FrameId(0),
                    bits: 592..607
                }));
            }
        }
    }
}

#[test]
fn eac3_spectral_and_shared_controls_follow_coded_slots_and_final_outputs() {
    use analyzer_playback::{AudioChannels, AudioSharing};
    // Independently packed six-block frames, all-zero SNR. The first block
    // signals SPX for each full-bandwidth slot. Every later block reuses it.
    const PRIMARY: [u8; 64] = [
        0x0b, 0x77, 0x00, 0x1f, 0x32, 0x87, 0xc2, 0x1f, 0xb0, 0x00, 0x00, 0x00, 0x40, 0x1f, 0x10,
        0x45, 0x2c, 0x7c, 0xf9, 0xf3, 0xe3, 0x2d, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0xdf, 0x40,
    ];
    const REAR: [u8; 64] = [
        0x0b, 0x77, 0x40, 0x1f, 0x35, 0x87, 0xd0, 0x20, 0x11, 0x0f, 0xc0, 0x78, 0x00, 0x00, 0x40,
        0x00, 0x01, 0xc0, 0x1f, 0x10, 0x45, 0x2f, 0x88, 0x22, 0x95, 0xc7, 0xcf, 0x9f, 0x3e, 0x31,
        0xf3, 0xe7, 0xcf, 0x8c, 0x7c, 0xfb, 0x2d, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x9e, 0x15,
    ];
    const STEREO_LFE: [u8; 64] = [
        0x0b, 0x77, 0x00, 0x1f, 0x35, 0x87, 0xc2, 0x1f, 0x80, 0xf0, 0x00, 0x00, 0x80, 0x00, 0x00,
        0x00, 0xe0, 0x0f, 0x88, 0x22, 0x97, 0xc4, 0x11, 0x4a, 0xe3, 0xe7, 0xcf, 0x9f, 0x18, 0xf9,
        0xf3, 0xe7, 0xc6, 0x3e, 0x7d, 0x96, 0xe0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x5f, 0xa0,
    ];
    const REPLACE: [u8; 64] = [
        0x0b, 0x77, 0x40, 0x1f, 0x34, 0x87, 0xda, 0x00, 0x01, 0x0f, 0xc0, 0x78, 0x00, 0x00, 0x00,
        0x00, 0x2c, 0x00, 0x31, 0xf3, 0xe7, 0xcf, 0x9f, 0x3e, 0x31, 0xf3, 0xe7, 0xcf, 0x9f, 0x3e,
        0x32, 0xdc, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0xb8, 0x4b,
    ];
    let decode = |independent: &[u8], dependent: &[u8]| {
        let data = [independent, dependent].concat().repeat(3);
        let session = Inputs::from_bytes("spx.eac3", data.into(), None).unwrap();
        let mut cursor = playback().audio();
        cursor.select_program(Some(AudioProgram::Complete(0)));
        cursor
            .decode_audio(&session, FrameId(1))
            .unwrap()
            .analysis()
    };
    // Dependent acmod 2 with an LFE slot and chanmap 0x0201. The rear
    // pair comes after LFE in PCM order and before it in bitstream order.
    let audio = decode(&PRIMARY, &REAR);
    let probe = audio.probe.as_ref().unwrap();
    let selected = |channel| {
        audio
            .region_page(Some(channel), Some(770), 0, 64)
            .indices
            .into_iter()
            .map(|i| &probe.regions[i])
            .collect::<Vec<_>>()
    };
    let rematrix = AudioChannels::routed([2, 3], AudioSharing::Rematrix);
    let center = selected(0);
    let spx = center
        .iter()
        .find(|r| r.label.ends_with("Spectral extension"))
        .unwrap();
    assert_eq!(spx.channels, AudioChannels::Output(0));
    assert_eq!(spx.series[0].values, [49., 61., 73.]);
    assert_eq!(spx.series[2].values, [1., 1.25, 1.5]);
    assert_eq!(spx.series[3].values, [0.; 3]);
    assert_eq!(
        spx.sources
            .iter()
            .map(|s| (s.frame_id, s.bits.clone()))
            .collect::<Vec<_>>(),
        [(FrameId(1), 1122..1131), (FrameId(1), 1131..1156)]
    );
    assert!(
        selected(1)
            .iter()
            .all(|r| !r.label.ends_with("Spectral extension") && !r.label.ends_with("Rematrix"))
    );
    for ch in [2, 3] {
        let regions = selected(ch);
        assert!(regions.iter().any(|r| r.channels == rematrix));
        let extension = regions
            .iter()
            .find(|r| r.label.ends_with("Spectral extension"))
            .unwrap();
        assert_eq!(extension.channels, AudioChannels::Output(ch));
        assert!(
            extension
                .sources
                .iter()
                .all(|src| src.bits.start >= 1536 && src.bits.end < 1837)
        );
    }
    // Only LFE survives from the independent frame after both front
    // channels are replaced. No shared controls should escape unassigned.
    let replaced = decode(&STEREO_LFE, &REPLACE);
    let all = &replaced.probe.as_ref().unwrap().regions;
    assert!(all.iter().all(|r| r.channels != AudioChannels::Unmapped));
    assert!(all.iter().all(|r| !r.label.ends_with("Spectral extension")));
    assert_eq!(
        all.iter().filter(|r| r.label.ends_with("Rematrix")).count(),
        6
    );
}

#[test]
fn eac3_missing_programme_is_a_gap_not_a_fallback_or_a_failed_restart() {
    const PACKET: usize = 1152;
    const FIRST_PROGRAMME: usize = 512;
    let bytes = [
        &PROGRAMMES[..PACKET + FIRST_PROGRAMME],
        &PROGRAMMES[2 * PACKET..],
    ]
    .concat();
    let s = Inputs::from_bytes("restart.eac3", bytes.into(), None).unwrap();
    let mut cursor = playback().audio();
    cursor.select_program(Some(AudioProgram::Complete(1)));
    let active = AtomicBool::new(false);
    assert!(matches!(
        analyze_audio_context(cursor.fresh(), &s, FrameId(1), 1, &active),
        Err(AudioContextError::Decode(_))
    ));
    let ctx = analyze_audio_context(cursor.fresh(), &s, FrameId(2), 1, &active).unwrap();
    assert_eq!(ctx.skipped, 1);
    assert_eq!(ctx.pcm.gaps.len(), 1);
    assert_eq!(ctx.pcm.gaps[0], 1536..3072);
    assert!(matches!(
        decode_audio_interval(cursor.fresh(), &s, FrameId(0), 0..96_000, &active),
        Err(AudioContextError::IncompleteInterval { .. })
    ));
    let cold = Inputs::from_bytes(
        "cold.eac3",
        Bytes::from_static(&PROGRAMMES[2 * PACKET..]),
        None,
    )
    .unwrap();
    let fresh = cursor.fresh().decode_audio(&cold, FrameId(0)).unwrap();
    let restarted = cursor.decode_audio(&s, FrameId(2)).unwrap();
    assert_eq!(restarted.samples, fresh.samples);
    let analysis = restarted.analysis();
    for channel in 0..3 {
        let first = analysis
            .region_page(Some(channel), Some(1), 0, 1)
            .window
            .unwrap();
        assert!(first.previous.is_none());
        let next = analysis
            .region_page(Some(channel), Some(257), 0, 1)
            .window
            .unwrap();
        assert_eq!(next.previous.unwrap().sources, first.current.sources);
    }
    assert_eq!(ctx.pcm.samples[3072 * 3..], fresh.samples);

    // Scanning backwards through a valid successor must also stop at
    // the missing programme, without dropping the successor's overlap.
    let tail = &PROGRAMMES[PACKET..];
    let restored = [&PROGRAMMES[..PACKET + FIRST_PROGRAMME], tail].concat();
    let restored = Inputs::from_bytes("restored.eac3", restored.into(), None).unwrap();
    let run = Inputs::from_bytes("run.eac3", Bytes::from_static(tail), None).unwrap();
    let after_gap = cursor.fresh().decode_audio(&restored, FrameId(3)).unwrap();
    let expected = cursor.fresh().decode_audio(&run, FrameId(1)).unwrap();
    assert_eq!(after_gap.samples, expected.samples);
    let page = after_gap.analysis().region_page(Some(0), Some(0), 0, 32);
    let previous = page.window.unwrap().previous.unwrap();
    assert!(previous.sources.iter().all(|s| s.frame_id == FrameId(2)));
}

#[test]
fn matroska_eac3_lace_recovers_packet_clocks_and_overlap_on_seek() {
    use analyzer_inputs::MatroskaSession;

    // 48 kHz mono, one and two blocks. The same 64-byte zero-allocation
    // syncframes as codec-ac3's silent_frame(0, code, 0), including CRC.
    let mut one = [0_u8; 64];
    one[..19].copy_from_slice(&[
        0x0b, 0x77, 0, 0x1f, 2, 0x87, 0xc4, 0x3f, 0x60, 0, 0, 0xc7, 0xcf, 0x9f, 0x3e, 0x7c, 0xf8,
        0xcb, 0x7b,
    ]);
    one[62..].copy_from_slice(&[0x1a, 0xd3]);
    let mut two = [0_u8; 64];
    two[..21].copy_from_slice(&[
        0x0b, 0x77, 0, 0x1f, 0x12, 0x87, 0xc4, 0x3f, 0x60, 0, 0, 0x18, 0xf9, 0xf3, 0xe7, 0xcf,
        0x9f, 0x19, 0x6f, 0x60, 0x16,
    ]);
    two[62..].copy_from_slice(&[9, 0xa5]);

    // Start with real, nonzero overlap. Equal byte sizes in the following
    // fixed laces do not imply equal sample counts.
    let movie = open(Bytes::from_static(MOVIE));
    let start = compressed(&movie, &track(&movie, 3)[..1]);
    let track = b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x02\x86\x86A_EAC3";
    let mut bytes = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\x18\x53\x80\x67\xff".to_vec();
    bytes.extend(element(&[0x16, 0x54, 0xae, 0x6b], &element(&[0xae], track)));
    bytes.extend(b"\x1f\x43\xb6\x75\xff\xe7\x81\0");
    bytes.extend(element(&[0xa3], &[&b"\x81\0\0\x80"[..], &start].concat()));
    for (ms, packets) in [(32, &[one, two][..]), (48, &[one, one, one][..])] {
        let mut body = vec![0x81, 0, ms, 4, packets.len() as u8 - 1];
        for packet in packets {
            body.extend(packet);
        }
        let mut group = element(&[0xa1], &body);
        group.extend(element(&[0x9b], &[16]));
        bytes.extend(element(&[0xa0], &group));
    }
    let s = Inputs::from_bytes("lace.mka", bytes.into(), None).unwrap();
    let raw = [&start[..], &one, &two, &one, &one, &one].concat();
    let bare = Inputs::from_bytes("same.ec3", raw.into(), None).unwrap();
    let ids = [0, 1, 2, 3, 4, 5].map(FrameId);
    let ns = [
        0, 32_000_000, 37_333_333, 48_000_000, 53_333_333, 58_666_667, 64_000_000,
    ];
    let mut forward = playback().audio();
    let mut reference = playback().audio();
    let mut expected = Vec::new();
    for (i, id) in ids.into_iter().enumerate() {
        assert_eq!(s.frame_time(id).unwrap().elapsed_ticks, i128::from(ns[i]));
        assert_eq!(
            s.matroska_sample(id).unwrap().duration_ns,
            Some(ns[i + 1] - ns[i])
        );
        let want = reference.decode_audio(&bare, id).unwrap();
        assert!(
            forward
                .decode_request(&s, id, AudioPurpose::Pcm, &mut || false)
                .unwrap()
                .samples
                == want.samples
        );
        expected.push(want.samples);
    }
    assert!(expected[1].iter().any(|v| v.abs() > 0.001));
    for (id, pcm) in ids.into_iter().zip(expected).rev() {
        assert!(playback().audio().decode_audio(&s, id).unwrap().samples == pcm);
    }
}

#[test]
fn eac3_preroll_validates_the_nearest_mp4_declaration_before_older_packets() {
    let mut s = open(MOVIE);
    let ids = track(&s, 3);
    // Keep the valid sample index. Damage the first CRC, then replace
    // the next syncframe's 48 kHz rate with 44.1 kHz and its matching
    // CRC. The nearby declaration error must win before the old CRC.
    let mut bytes = MOVIE.to_vec();
    bytes[s.frame(ids[0]).unwrap().payload_range.end - 1] ^= 1;
    let packet = &mut bytes[s.frame(ids[1]).unwrap().payload_range.clone()];
    packet[4] = 0x72;
    packet[254..].copy_from_slice(&[0x94, 0x39]);
    s.source = analyzer_core::ByteSource::from_bytes("audio.mp4", bytes.into());
    let error = playback().audio().decode_audio(&s, ids[2]).unwrap_err();
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "eac3.packet", "{report}");
    assert!(
        report
            .to_string()
            .contains(&format!("frame_id={}", ids[1].0)),
        "{report}"
    );
    assert!(report.to_string().contains("sample_rate"), "{report}");
}

#[test]
fn enhanced_ac3_config_changes_and_edits_follow_the_primary_pcm_clock() {
    let src = open(MOVIE);
    let ids = track(&src, 3);
    let config = src.mp4_record(ids[0]).unwrap().config.unwrap();
    let dec3 = &MOVIE[src.frame(config).unwrap().byte_range.clone()];
    let packets: Vec<_> = ids[..4]
        .iter()
        .map(|&id| &MOVIE[src.frame(id).unwrap().byte_range.clone()])
        .collect();
    let chunk = |range: std::ops::Range<usize>| AudioChunk {
        channels: 1,
        sample_size: 16,
        config: dec3,
        packets: &packets[range],
    };
    let s = audio_movie(
        b"ec-3",
        b"dec3",
        &[(4, 1536)],
        &[chunk(0..2), chunk(2..4)],
        Some((7, 6144 - 18)),
    );
    let frames = track(&s, 1);
    assert_eq!(frames.len(), 4);
    let record = |i: usize| s.mp4_record(frames[i]).unwrap();
    assert_eq!(record(0).config, record(1).config);
    assert_ne!(record(1).config, record(2).config);
    assert_eq!(record(2).config, record(3).config);
    assert_eq!(record(0).audible_samples(), Some(7..1536));
    assert_eq!(record(3).audible_samples(), Some(0..1525));
    let mut worker = playback().audio();
    for &id in frames.iter().rev() {
        let pcm = worker.decode_audio(&s, id).unwrap();
        assert_eq!(pcm.sample_rate, 48_000);
    }
    let almost = single_audio_chunk(b"ec-3", 1, (b"dec3", dec3), 1535, &packets, None);
    for id in track(&almost, 1) {
        assert_eq!(
            almost.mp4_record(id).unwrap().audible_samples(),
            Some(0..1536)
        );
    }
}
