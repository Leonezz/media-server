//! ISO/IEC 14496-12:2026 §8.8.12.1. The first SVT-AV2 fragment leaves a
//! picture pending. A closed key under a second sample description can
//! release that picture only if the track's decode timeline is continuous.

use std::{collections::HashMap, path::Path};

use super::av2_export::sample_ids;
use super::av2_point::{
    DUAL, REORDER_OFFSETS, global_config, missing_global_point, narrow_global_key,
    reordered_samples,
};
use super::*;
use analyzer_inputs::{
    AnalysisSession, ByteSource, ExportRange, InputOptions, Inputs, RecordingReader,
    export_sample_bytes, formats,
    ingest::elementary::assemblies,
    presentation::{DisplayRelease, PictureId},
};
use mp4_adapter::fragment::{TrackFragmentDefaults, index_fragment, index_fragment_with_durations};
use mp4_formats::boxes::{
    Av2SampleEntryKind::{Au02, Av02},
    MovieFragmentBox, MovieFragmentHeaderBox, TfhdFlags, TrackFragmentBox,
    TrackFragmentDecodeTimeBox, TrackFragmentHeaderBox, TrackRunBox, TrunSample,
};

const IVF: &[u8] = include_bytes!("../svt-av2.ivf");
const STEP: u32 = 40;

fn init() -> Vec<u8> {
    init_at(1000)
}

fn init_at(timescale: u32) -> Vec<u8> {
    let mut first = av2_entry(Av02, [&[0, 0][..], &IVF[46..68]].concat());
    let mut second = av2_entry(Au02, vec![0, 0]);
    for entry in [&mut first, &mut second] {
        let SampleEntry::Av2 { visual, .. } = entry else {
            unreachable!()
        };
        *visual = VisualSampleEntryHeader::new(128, 96);
    }
    let mut table = single_stbl(first, Vec::new(), STEP, 0);
    table.stsd.entries.push(second);
    build_mp4(&fragment_movie(table, timescale, 128, 96), &[]).to_vec()
}

fn fragment_movie(table: SampleTableBox, timescale: u32, width: u16, height: u16) -> MovieBox {
    MovieBox {
        mvhd: MovieHeaderBox {
            next_track_id: 2,
            ..Default::default()
        },
        tracks: vec![make_track(
            TrackHeaderBox::default_video(1, width, height, 0),
            HandlerType::Video,
            "Video",
            *b"und",
            timescale,
            0,
            table,
        )],
        mvex: Some(MovieExtendsBox {
            mehd: None,
            trexs: vec![TrackExtendsBox {
                full_header: FullBoxHeader::new(0, 0),
                track_id: 1,
                default_sample_description_index: 1,
                default_sample_duration: 0,
                default_sample_size: 0,
                default_sample_flags: SampleFlags::default(),
            }],
            leva: None,
            treps: Vec::new(),
        }),
        udta: None,
        meta: None,
        pssh: Vec::new(),
    }
}

pub(super) fn fragment(
    seq: u32,
    slot: u32,
    tfdt: Option<u64>,
    samples: &[(&[u8], u32)],
) -> MovieFragmentBox {
    let runs = samples
        .iter()
        .enumerate()
        .map(|(i, &(bytes, ticks))| TrackRunBox {
            full_header: FullBoxHeader::new(0, 0),
            sample_count: 1,
            data_offset: (i == 0).then_some(0),
            first_sample_flags: None,
            samples: vec![TrunSample {
                duration: Some(ticks),
                size: Some(bytes.len() as u32),
                flags: Some(if i == 0 {
                    SampleFlags::keyframe()
                } else {
                    SampleFlags::non_sync()
                }),
                ..Default::default()
            }],
        })
        .collect();
    MovieFragmentBox {
        mfhd: MovieFragmentHeaderBox {
            full_header: FullBoxHeader::new(0, 0),
            sequence_number: seq,
        },
        pssh: Vec::new(),
        trafs: vec![TrackFragmentBox {
            tfhd: TrackFragmentHeaderBox {
                full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
                track_id: 1,
                base_data_offset: None,
                sample_description_index: Some(slot),
                default_sample_duration: None,
                default_sample_size: None,
                default_sample_flags: None,
            },
            tfdt: tfdt.map(|base_media_decode_time| TrackFragmentDecodeTimeBox {
                full_header: FullBoxHeader::new(1, 0),
                base_media_decode_time,
            }),
            truns: runs,
            sdtp: None,
            sbgp: Vec::new(),
            sgpd: Vec::new(),
            saiz: Vec::new(),
            saio: Vec::new(),
            senc: None,
        }],
    }
}

fn append(bytes: &mut Vec<u8>, seq: u32, slot: u32, tfdt: Option<u64>, samples: &[(&[u8], u32)]) {
    append_fragment(bytes, fragment(seq, slot, tfdt, samples), samples);
}

pub(super) fn append_fragment(
    bytes: &mut Vec<u8>,
    mut moof: MovieFragmentBox,
    samples: &[(&[u8], u32)],
) {
    if !samples.is_empty() {
        let start = encode_box(FourCC::MOOF, &moof).unwrap().len() + 8;
        moof.trafs[0].truns[0].data_offset = Some(start as i32);
    }
    bytes.extend(encode_box(FourCC::MOOF, &moof).unwrap());
    if !samples.is_empty() {
        let payload = samples
            .iter()
            .flat_map(|(data, _)| data.iter().copied())
            .collect::<Vec<_>>();
        bytes.extend(encode_raw_box(FourCC::MDAT, &payload).unwrap());
    }
}

#[test]
fn complete_av2_waits_for_the_entire_file_across_fragments() {
    use super::av2_export::complete_av2;

    let mut bytes = init();
    assert!(complete_av2(bytes.clone().into()).is_err());
    append(
        &mut bytes,
        1,
        1,
        Some(0),
        &[(&IVF[68..286], STEP), (&IVF[300..530], STEP)],
    );
    let end = complete_av2(bytes.clone().into()).unwrap();
    assert_eq!(end.presentation().displays().len(), 2);
    assert_eq!(
        end.presentation().displays()[1].release,
        DisplayRelease::EndOfBitstream
    );
    for (seq, anchor) in [(2, 80), (2, 120), (2, 79), (3, 80)] {
        let mut file = bytes.clone();
        append(&mut file, seq, 2, Some(anchor), &[(&IVF[46..286], STEP)]);
        let whole = complete_av2(file.into());
        if anchor < 80 {
            assert!(whole.is_err(), "{seq} {anchor}");
        } else {
            let whole = whole.unwrap();
            let displays = whole.presentation().displays();
            assert_eq!(displays.len(), 3);
            assert!(
                displays
                    .iter()
                    .all(|d| d.release == DisplayRelease::Instruction)
            );
            assert_eq!(displays[1].trigger, displays[2].trigger);
        }
    }
    let mut duplicate = init();
    duplicate.extend_from_slice(&bytes);
    assert!(complete_av2(duplicate.into()).is_err());
    let mut truncated = bytes;
    append(&mut truncated, 2, 2, Some(80), &[(&IVF[46..286], STEP)]);
    truncated.truncate(truncated.len() - 8 - (286 - 46));
    assert!(complete_av2(truncated.into()).is_err());
}

fn recording(seq: u32, anchor: Option<u64>, empty: bool, last_duration: u32) -> AnalysisSession {
    let mut bytes = init();
    append(
        &mut bytes,
        1,
        1,
        Some(0),
        &[(&IVF[68..286], STEP), (&IVF[300..530], last_duration)],
    );
    if empty {
        append(&mut bytes, seq, 1, anchor, &[]);
    }
    append(
        &mut bytes,
        seq + u32::from(empty),
        2,
        if empty { None } else { anchor },
        &[(&IVF[46..286], STEP)],
    );
    Inputs::from_bytes("clock.mp4", bytes.into(), None).unwrap()
}

fn check_timeline(s: &AnalysisSession, anchor: u64, cut: bool) -> ExportRange {
    let frames: Vec<_> = s
        .frames
        .iter()
        .filter(|f| f.kind != FrameKind::Config)
        .collect();
    let [first, pending, last] = frames.as_slice() else {
        panic!("{:?}", s.diagnostics)
    };
    let records = [first, pending, last].map(|f| s.mp4_record(f.id).unwrap());
    assert_eq!(records.map(|r| r.source.description_index), [1, 1, 2]);
    assert_eq!(records.map(|r| r.clock().unwrap().dts), [0, 40, anchor]);
    assert_eq!(records.map(|r| r.gap_before), [false, false, cut]);
    let graph = s.presentation();
    assert_eq!(graph.pictures().len(), 3);
    let displays = graph.displays();
    let expected: &[u32] = if cut { &[0, 2] } else { &[0, 1, 2] };
    assert!(
        displays
            .iter()
            .map(|d| d.target)
            .eq(expected.iter().map(|&id| Ok(PictureId(id))))
    );
    if !cut {
        assert_eq!(displays[1].trigger, displays[2].trigger);
        assert_eq!(s.display_time(displays[1].id), s.frame_time(pending.id));
    }
    let recovered = ExportRange {
        start_frame: last.index,
        end_frame: last.index,
        snap_to_gop_idr: false,
    };
    assert!(export_sample_bytes(s, recovered).is_ok());
    assert!(export_sample_bytes(s, recovered.av2_annex_b(last.track_id)).is_ok());
    ExportRange {
        start_frame: first.index,
        ..recovered
    }
}

#[test]
fn flat_export_preflights_the_actual_rounded_stts_step_for_the_selected_range() {
    // At 90 kHz a 5 us step can be zero or one tick depending on origin.
    // Trimming to the second GOP changes the phase of the conversion.
    for (scale, steps, valid) in [
        (1_000_000, &[5, 40_000][..], false),
        (1_000_000, &[6, 40_000], true),
        (1_000_000, &[13, 5, 40_000], true),
        (1_000_000, &[20, 5, 40_000], false),
        (1_000, &[50_000_000, 40], false),
    ] {
        let mut bytes = init_at(scale);
        let samples: Vec<_> = steps.iter().map(|&step| (&IVF[68..286], step)).collect();
        append(&mut bytes, 1, 1, Some(0), &samples);
        let s = Inputs::from_bytes("stepped.mp4", bytes.into(), None).unwrap();
        let keys: Vec<_> = s
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::VideoKey)
            .collect();
        assert_eq!(keys.len(), steps.len(), "{:?}", s.diagnostics);
        let range = |start: usize| ExportRange {
            start_frame: keys[start].index,
            end_frame: keys.last().unwrap().index,
            snap_to_gop_idr: false,
        };
        assert_eq!(s.export_plan(range(0)).is_ok(), valid, "{steps:?}");
        assert_eq!(
            export_sample_bytes(&s, range(0)).is_ok(),
            valid,
            "{steps:?}"
        );
        assert!(export_sample_bytes(&s, range(0).av2_annex_b(TrackId(0))).is_ok());
        assert!(export_sample_bytes(&s, range(keys.len() - 1)).is_ok());
        if keys.len() == 3 {
            assert!(s.export_plan(range(1)).is_err(), "{steps:?}");
        }
    }
}

#[test]
fn rollback_and_overlap_cut_pending_display_and_export_at_the_recovered_key() {
    // 40 is equal to the preceding DTS and 79 is later. Both overlap the
    // preceding sample's declared interval [40, 80), just like a rollback.
    for anchor in [0, 40, 79] {
        for empty in [false, true] {
            let s = recording(2, Some(anchor), empty, STEP);
            let full = check_timeline(&s, anchor, true);
            assert!(s.export_plan(full).is_err());
            assert!(export_sample_bytes(&s, full).is_err());
        }
    }
}

#[test]
fn equal_fragment_dts_survives_inspection_but_cannot_form_a_flat_sample_table() {
    let s = recording(2, Some(40), false, 0);
    let full = check_timeline(&s, 40, false);
    assert!(s.export_plan(full).is_err());
    assert!(export_sample_bytes(&s, full).is_err());
}

#[test]
fn implicit_continuation_and_legal_tfdt_extensions_keep_the_delayed_picture() {
    for (seq, time, empty, last_duration, expected) in [
        (2, None, false, STEP, 80),
        (2, Some(80), false, STEP, 80),
        (3, Some(120), false, STEP, 120),
        (2, Some(120), true, 0, 120),
    ] {
        let s = recording(seq, time, empty, last_duration);
        let full = check_timeline(&s, expected, false);
        let pending = s
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoDelta)
            .unwrap();
        assert_eq!(
            s.mp4_record(pending.id).unwrap().clock().unwrap().duration,
            last_duration
        );
        // The physical trun duration remains inspectable. On export the
        // next tfdt may legally extend it, even after a skipped mfhd number.
        let bytes = export_sample_bytes(&s, full).unwrap();
        let remuxed = Inputs::from_bytes("roundtrip.mp4", bytes, None).unwrap();
        let clocks = remuxed
            .frames
            .iter()
            .filter_map(|f| remuxed.mp4_record(f.id)?.clock())
            .collect::<Vec<_>>();
        assert_eq!(clocks.len(), 3);
        for (clock, (start, duration)) in
            clocks
                .iter()
                .zip([(0, 40), (40, expected - 40), (expected, 40)])
        {
            let scale = u64::from(clock.timescale.get());
            assert_eq!(clock.dts * 1000, start * scale);
            assert_eq!(u64::from(clock.duration) * 1000, duration * scale);
        }
    }
}

fn track(track_id: u32, scale: u32, next: u64) -> TrackFragmentDefaults {
    TrackFragmentDefaults {
        track_id,
        timescale: NonZeroU32::new(scale).unwrap(),
        edit_shift_ns: 0,
        next_dts_ticks: Some(next),
        stsd_entry_count: 2,
        unsupported_essential_group: None,
    }
}

#[test]
fn track_clocks_are_independent_even_when_nanosecond_timestamps_coincide() {
    let defaults = |track_id| track(track_id, 2_000_000_000, 81);
    let mut tracks = HashMap::from([(1, defaults(1)), (2, defaults(2))]);
    let mut moof = fragment(1, 2, Some(80), &[(b"a", 1), (b"b", 1)]);
    let mut other = moof.trafs[0].clone();
    other.tfhd.track_id = 2;
    other.tfdt.as_mut().unwrap().base_media_decode_time = 81;
    moof.trafs.push(other);
    let mut decisions = Vec::new();
    let index = index_fragment_with_durations(
        moof.encode_to_bytes().unwrap(),
        0,
        &mut tracks,
        &[],
        |binding, result| {
            let row = result.unwrap();
            decisions.push((binding.track_id, binding.dts_ticks.unwrap(), row.after_gap));
        },
    )
    .unwrap();
    assert_eq!(
        decisions,
        [
            (1, 80, true),
            (1, 81, false),
            (2, 81, false),
            (2, 82, false)
        ]
    );
    assert!(index.trailing_gaps.is_empty() && index.issues.is_empty());
    assert_eq!(tracks[&1].next_dts_ticks, Some(82));
    assert_eq!(tracks[&2].next_dts_ticks, Some(83));
}

#[test]
fn several_trafs_of_one_track_use_decode_order_for_overlap_and_the_next_clock() {
    // The early sample is [80, 120). In the overlap case the short
    // replacement ends at 92, so blindly taking the largest end is wrong.
    for (scale, prior, first_duration, late, duration, cut) in [
        (1000, 80, STEP, 120, STEP, false),
        (1000, 160, STEP, 120, STEP, false),
        (1000, 80, STEP, 90, 2, true),
        (2_000_000_000, 80, 1, 81, 1, false),
    ] {
        for reverse in [false, true] {
            let mut tracks = HashMap::from([(1, track(1, scale, prior))]);
            let mut moof = fragment(2, 1, Some(80), &[(b"early", first_duration)]);
            let mut second = fragment(2, 1, Some(late), &[(b"late", duration)])
                .trafs
                .remove(0);
            second.truns[0].data_offset = Some(5);
            moof.trafs.push(second);
            if reverse {
                moof.trafs.reverse();
            }
            let index =
                index_fragment(moof.encode_to_bytes().unwrap(), 0, &mut tracks, &[]).unwrap();
            assert_eq!(
                index
                    .samples
                    .iter()
                    .map(|r| (r.sample.clock.dts, r.after_gap))
                    .collect::<Vec<_>>(),
                [(80, prior > 80), (late, cut)]
            );
            assert_eq!(tracks[&1].next_dts_ticks, Some(late + u64::from(duration)));
        }
    }
}

#[test]
fn media_ticks_drive_fractional_av2_export_without_inventing_a_ci_clock() {
    use analyzer_inputs::ingest::elementary::FrameSyntax;
    // The movie and media clocks differ. Two 1001/24000 intervals and a
    // shorter tail do not identify any particular AV2 timing_info syntax.
    let mut bytes = init_at(24_000);
    let samples = [(0, 1001), (1001, 1001), (2002, 408)];
    for (i, (dts, duration)) in samples.into_iter().enumerate() {
        append(
            &mut bytes,
            i as u32 + 1,
            1,
            Some(dts),
            &[(&IVF[68..286], duration)],
        );
    }
    let s = Inputs::from_bytes("fractional.mp4", bytes.into(), None).unwrap();
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), samples.len(), "{:?}", s.diagnostics);
    for (frame, (dts, duration)) in frames.iter().zip(samples) {
        let record = s.mp4_record(frame.record).unwrap();
        let clock = record.clock().unwrap();
        assert_eq!(
            (clock.timescale.get(), clock.dts, clock.duration),
            (24_000, dts, duration)
        );
        assert_eq!(clock.pts(), i128::from(dts));
        assert_eq!(record.dts_ns, dts * 1_000_000_000 / 24_000);
        assert_eq!(record.pts_ns, record.dts_ns);
        assert!(matches!(
            frame.syntax,
            FrameSyntax::Av2 { content: None, .. }
        ));
    }
    let range = ExportRange {
        start_frame: s.frame(frames[0].record).unwrap().index,
        end_frame: s.frame(frames[2].record).unwrap().index,
        snap_to_gop_idr: false,
    };
    let raw = export_sample_bytes(&s, range.av2_annex_b(s.tracks[0].id)).unwrap();
    assert_eq!(raw.as_ref(), IVF[44..286].repeat(3));
    let flat = export_sample_bytes(&s, range).unwrap();
    let roundtrip = Inputs::from_bytes("flat.mp4", flat, None).unwrap();
    let clocks: Vec<_> = roundtrip
        .frames
        .iter()
        .filter_map(|f| roundtrip.mp4_record(f.id)?.clock())
        .collect();
    assert_eq!(clocks.len(), 3);
    for (clock, (dts, duration)) in clocks.iter().zip(samples) {
        let scale = u128::from(clock.timescale.get());
        let end = u128::from(clock.dts) + u128::from(clock.duration);
        let expected_end = u128::from(dts + u64::from(duration)) * scale;
        assert!((u128::from(clock.dts) * 24_000).abs_diff(u128::from(dts) * scale) <= 12_000);
        assert!((end * 24_000).abs_diff(expected_end) <= 12_000);
        assert_eq!(clock.pts(), i128::from(clock.dts));
    }
    assert_eq!(clocks[2].duration * 1000, 17 * clocks[2].timescale.get());
}

fn point_init(entry: SampleEntry) -> Vec<u8> {
    let table = single_stbl(entry, Vec::new(), STEP, 0);
    point_header(
        &fragment_movie(table, 1_000, 64, 64),
        vec![FourCC::CMFC, FourCC::AV02],
    )
}

fn point_header(movie: &MovieBox, compatible_brands: Vec<FourCC>) -> Vec<u8> {
    let ftyp = FileTypeBox {
        major_brand: FourCC::ISO6,
        minor_version: 0,
        compatible_brands,
    };
    [
        encode_box(FourCC::FTYP, &ftyp).unwrap(),
        encode_box(FourCC::MOOV, movie).unwrap(),
    ]
    .concat()
}

fn global_media(key: &[u8]) -> Vec<u8> {
    let mut media = Vec::new();
    // §8.8.5 and §8.8.12.1. Sequence numbers need not be consecutive.
    // The second anchor extends the first sample by one tick.
    for (seq, time, sample) in [
        (8, 1000, key),
        (12, 1041, &DUAL[182..233]),
        (13, 1081, &DUAL[235..]),
    ] {
        let samples = [(sample, STEP)];
        let mut moof = fragment(seq, 1, Some(time), &samples);
        if seq != 8 {
            moof.trafs[0].truns[0].samples[0].flags = Some(SampleFlags::non_sync());
        }
        append_fragment(&mut media, moof, &samples);
    }
    media
}

fn temporal_media(samples: &[&[u8]]) -> Vec<u8> {
    let mut media = Vec::new();
    // The last movie fragment contains only pictures outside point 0:1:0.
    for (n, range) in [0..1, 1..2, 2..samples.len()].into_iter().enumerate() {
        let start = range.start;
        let run: Vec<_> = samples[range].iter().map(|&s| (s, STEP)).collect();
        let mut moof = fragment(n as u32 + 1, 1, Some(start as u64 * u64::from(STEP)), &run);
        for (i, trun) in moof.trafs[0].truns.iter_mut().enumerate() {
            trun.full_header = FullBoxHeader::new(1, 0);
            trun.samples[0].composition_time_offset = Some(REORDER_OFFSETS[start + i].into());
            if start + i != 0 {
                trun.samples[0].flags = Some(SampleFlags::non_sync());
            }
        }
        append_fragment(&mut media, moof, &run);
    }
    media
}

fn point(id: &str) -> InputOptions {
    InputOptions::default()
        .with_av2_operating_point(InputOptions::parse_av2_operating_point(id).unwrap())
}

fn paired(init: &[u8], media: &[u8], options: InputOptions) -> AnalysisSession {
    let dir = tempfile::tempdir().unwrap();
    let init_path = dir.path().join("header.mp4");
    let media_path = dir.path().join("sample.m4s");
    std::fs::write(&init_path, init).unwrap();
    std::fs::write(&media_path, media).unwrap();
    let joined = ByteSource::from_bytes("joined.mp4", [init, media].concat().into());
    let whole = options.open_source(joined, formats::MP4).unwrap();
    let expected = assemblies(&whole).unwrap();
    let check = |first: &Path, second: &Path| {
        let (path, s) = options.pair(first, second, &mut ()).unwrap().unwrap();
        assert_eq!(path, media_path);
        assert_eq!(s.frames, whole.frames);
        assert_eq!(s.packets, whole.packets);
        assert_eq!(s.sub_units, whole.sub_units);
        assert_eq!(s.diagnostics, whole.diagnostics);
        assert_eq!(s.presentation().actions(), whole.presentation().actions());
        assert_eq!(s.presentation().displays(), whole.presentation().displays());
        let index = assemblies(&s).unwrap();
        assert_eq!(
            index.requested_av2_operating_point(),
            options.av2_operating_point()
        );
        assert_eq!(index.av2_complete_stream(), options.av2_complete_stream());
        assert_eq!(index.frames(), expected.frames());
        for id in sample_ids(&s) {
            let record = s.frame(id).unwrap();
            let first = record.sub_units[0];
            assert_eq!(
                index.av2_point_binding(first),
                expected.av2_point_binding(first)
            );
            let offset = record.payload_range.start - init.len();
            assert_eq!(
                s.source.file_position(record.payload_range.start),
                Some((media_path.as_path(), offset as u64))
            );
            if let Some(binding) = index.av2_point_binding(first) {
                let pos = s.sub_unit(binding.source).unwrap().byte_range.start;
                let original = if pos < init.len() {
                    (init_path.as_path(), pos as u64)
                } else {
                    (media_path.as_path(), (pos - init.len()) as u64)
                };
                assert_eq!(s.source.file_position(pos), Some(original));
            }
        }
        s
    };
    check(&media_path, &init_path);
    check(&init_path, &media_path)
}

#[test]
fn paired_global_ops_preserve_file_coordinates_across_movie_fragments() {
    let key = [&DUAL[58..102], &DUAL[135..180]].concat();
    for (entry, first, external) in [
        (global_config(), &key[..], true),
        (global_config(), &DUAL[2..180], false),
        (av2_entry(Au02, vec![7, 255]), &DUAL[2..180], false),
    ] {
        let init = point_init(entry);
        let media = global_media(first);
        let choice = point("31:1:0");
        for options in [choice, choice.with_av2_complete_stream()] {
            let s = paired(&init, &media, options);
            let index = assemblies(&s).unwrap();
            let ids = sample_ids(&s);
            assert_eq!(ids.len(), 3);
            assert_eq!(s.presentation().displays().len(), 9);
            for (id, time) in ids.iter().zip([1000, 1041, 1081]) {
                let sample = s.frame(*id).unwrap();
                let binding = index.av2_point_binding(sample.sub_units[0]).unwrap();
                let source = s.sub_unit(binding.source).unwrap();
                assert_eq!(source.byte_range.start < init.len(), external);
                assert_eq!(
                    s.source.slice(source.byte_range.clone()).unwrap(),
                    &DUAL[11..27]
                );
                assert_eq!(binding.replay_start, s.frame(ids[0]).unwrap().sub_units[0]);
                assert_eq!(index.for_record(*id).count(), 3);
                assert_eq!(sample.pts_ms, time);
            }
        }
    }
}

#[test]
fn paired_local_ops_release_only_at_an_explicit_end_after_a_filtered_fragment() {
    let (entry, samples) = reordered_samples();
    let init = point_init(entry);
    let media = temporal_media(&samples);
    let choice = point("0:1:0");
    for options in [InputOptions::default(), choice] {
        for request in [options, options.with_av2_complete_stream()] {
            let s = paired(&init, &media, request);
            let ids = sample_ids(&s);
            assert_eq!(ids.len(), 12);
            let graph = s.presentation();
            if request.av2_operating_point().is_none() {
                assert_eq!(graph.displays().len(), 12);
                continue;
            }
            let report: serde_json::Value =
                serde_json::from_str(&export_doctor_json(&s).unwrap()).unwrap();
            assert_eq!(report["session"], "header.mp4 + sample.m4s");
            let issue = s
                .diagnostics
                .iter()
                .find(|d| d.code == "PTS_DISCONTINUITY")
                .unwrap();
            for at in [
                s.frame(issue.frame_id.unwrap())
                    .unwrap()
                    .payload_range
                    .start,
                s.packet(issue.packet_id.unwrap()).unwrap().byte_range.start,
            ] {
                assert_eq!(
                    s.source.relative_file_position(at),
                    Some((Path::new("sample.m4s"), (at - init.len()) as u64))
                );
            }
            let index = assemblies(&s).unwrap();
            for id in &ids[2..] {
                let first = s.frame(*id).unwrap().sub_units[0];
                assert!(index.av2_point_binding(first).is_some());
                assert_eq!(index.for_record(*id).count(), 0);
            }
            assert_eq!(
                graph.displays().len(),
                1 + usize::from(request.av2_complete_stream())
            );
            if request.av2_complete_stream() {
                let end = &graph.displays()[1];
                assert_eq!(end.release, DisplayRelease::EndOfBitstream);
                assert_eq!(end.target, Ok(PictureId(3)));
                assert_eq!(s.display_clock_record(end.id), Some(ids[1]));
                assert_eq!(
                    s.display_time(end.id).unwrap().checked_micros(),
                    Some(320_000)
                );
            }
        }
    }
}

#[test]
fn paired_av2_never_falls_back_when_a_point_or_its_history_is_missing() {
    use codec_av2::{assembly::Av2AssemblyError, errors::Av2CodecError};
    let dir = tempfile::tempdir().unwrap();
    let init_path = dir.path().join("init.mp4");
    let media_path = dir.path().join("media.m4s");
    let file = dir.path().join("whole.mp4");
    let missing = missing_global_point();
    let (entry, mut samples) = reordered_samples();
    // Only the first T0 pictures are retained. A later, excluded SEF
    // still needs the original T3 picture for slot 3.
    samples.remove(2);
    for (init, media, id, broken) in [
        (
            point_init(av2_entry(Au02, vec![7, 255])),
            global_media(&missing),
            "31:1:0",
            0,
        ),
        (point_init(entry), temporal_media(&samples), "0:1:0", 2),
    ] {
        std::fs::write(&init_path, &init).unwrap();
        std::fs::write(&media_path, &media).unwrap();
        std::fs::write(&file, [init, media].concat()).unwrap();
        let all = Inputs::open_file(&file).unwrap();
        let offset = all
            .frame(sample_ids(&all)[broken])
            .unwrap()
            .payload_range
            .start;
        let choice = point(id);
        for options in [choice, choice.with_av2_complete_stream()] {
            assert!(options.pair(&init_path, &file, &mut ()).unwrap().is_none());
            assert!(options.pair(&file, &media_path, &mut ()).unwrap().is_none());
            for err in [
                options.open_file(&file).unwrap_err(),
                options.pair(&init_path, &media_path, &mut ()).unwrap_err(),
                options.pair(&media_path, &init_path, &mut ()).unwrap_err(),
            ] {
                let failure = yams_diagnostics::find_source::<Av2CodecError>(&err).unwrap();
                assert_eq!(failure.assembly_offset(), Some(offset));
                assert!(matches!(
                    (broken, failure),
                    (
                        0,
                        Av2CodecError::Assembly {
                            problem: Av2AssemblyError::MissingOperatingPoint {
                                x: 31,
                                id: 1,
                                index: 0
                            },
                            ..
                        }
                    ) | (2, Av2CodecError::FrameHeader { .. })
                ));
            }
        }
    }
}

fn two_track_header(mut second: TrackBox) -> Vec<u8> {
    let table = single_stbl(global_config(), Vec::new(), STEP, 0);
    let mut movie = fragment_movie(table, 1_000, 64, 64);
    movie.mvhd.next_track_id = 3;
    second.tkhd.track_id = 2;
    movie.tracks.push(second);
    let defaults = &mut movie.mvex.as_mut().unwrap().trexs;
    defaults.push(TrackExtendsBox {
        track_id: 2,
        ..defaults[0]
    });
    point_header(&movie, vec![FourCC::AV02])
}

fn two_video_tracks(second_key: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let second = video_movie(av2_entry(Au02, vec![7, 255]), &[])
        .tracks
        .remove(0);
    let init = two_track_header(second);
    let first_key = [&DUAL[58..102], &DUAL[135..180]].concat();
    let samples = [(&first_key[..], STEP), (second_key, STEP)];
    let mut moof = fragment(1, 1, Some(0), &samples[..1]);
    let mut other = fragment(1, 1, Some(0), &samples[1..]).trafs.remove(0);
    other.tfhd.track_id = 2;
    moof.trafs.push(other);
    let start = encode_box(FourCC::MOOF, &moof).unwrap().len() + 8;
    moof.trafs[1].truns[0].data_offset = Some((start + first_key.len()) as i32);
    let mut media = Vec::new();
    append_fragment(&mut media, moof, &samples);
    (init, media)
}

#[test]
fn paired_tracks_resolve_the_same_point_only_from_their_own_declarations() {
    use codec_av2::{assembly::Av2AssemblyError, errors::Av2CodecError};
    let (init, media) = two_video_tracks(&narrow_global_key());
    let (same_init, missing) = two_video_tracks(&missing_global_point());
    assert_eq!(init, same_init);
    let dir = tempfile::tempdir().unwrap();
    let header = dir.path().join("init.mp4");
    let bad = dir.path().join("missing.m4s");
    std::fs::write(&header, &init).unwrap();
    std::fs::write(&bad, missing).unwrap();
    let point = point("31:1:0");
    for options in [point, point.with_av2_complete_stream()] {
        let s = paired(&init, &media, options);
        assert_eq!(s.presentation().displays().len(), 5);
        let index = assemblies(&s).unwrap();
        let ids = sample_ids(&s);
        assert_eq!(ids.len(), 2);
        for (id, count) in ids.into_iter().zip([3, 2]) {
            let sample = s.frame(id).unwrap();
            assert_eq!(index.for_record(id).count(), count);
            let binding = index.av2_point_binding(sample.sub_units[0]).unwrap();
            let owner = s.sub_unit(binding.source).unwrap().frame_id;
            assert_eq!(s.frame(owner).unwrap().track_id, sample.track_id);
            assert_eq!(owner == id, count == 2);
        }
        // The first entry has two local av2C prefixes that cannot precede
        // the pictures in one TU. Export track 1 using only its in-band OPS.
        let request = ExportRange {
            start_frame: 0,
            end_frame: s.frames.len() - 1,
            snap_to_gop_idr: false,
        }
        .av2_annex_b(TrackId(1));
        if options.av2_complete_stream() {
            let selected = export_sample_bytes(&s, request).unwrap();
            let key = narrow_global_key();
            assert_eq!(
                selected.as_ref(),
                [&DUAL[..2], &key[..88], &DUAL[102..168]].concat()
            );
            assert!(
                s.export_plan(request.range.av2_annex_b(TrackId(0)))
                    .is_err()
            );
        } else {
            assert!(s.export_plan(request).is_err());
        }
        let error = options.pair(&header, &bad, &mut ()).unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<Av2CodecError>(&error),
            Some(Av2CodecError::Assembly {
                problem: Av2AssemblyError::MissingOperatingPoint {
                    x: 31,
                    id: 1,
                    index: 0
                },
                ..
            })
        ));
    }
}

#[test]
fn paired_source_copy_preserves_the_initialization_and_all_tracks_in_file_order() {
    use analyzer_inputs::{
        AnalyzerError,
        export::{ExistingFile, write_sample},
    };
    let dir = tempfile::tempdir().unwrap();
    let header = dir.path().join("header.mp4");
    let fragment = dir.path().join("sample.m4s");
    let (entry, samples) = reordered_samples();
    for ((init, media), id, pictures) in [
        ((point_init(entry), temporal_media(&samples)), "0:1:0", 12),
        (two_video_tracks(&narrow_global_key()), "31:1:0", 8),
    ] {
        std::fs::write(&header, &init).unwrap();
        std::fs::write(&fragment, &media).unwrap();
        let joined = [&init[..], &media].concat();
        let point = point(id);
        for options in [point, point.with_av2_complete_stream()] {
            let (_, s) = options.pair(&fragment, &header, &mut ()).unwrap().unwrap();
            assert!(s.source.input_files().eq([&header, &fragment]));
            assert_eq!(s.source.file_position(0), Some((header.as_path(), 0)));
            assert_eq!(
                s.source.file_position(init.len()),
                Some((fragment.as_path(), 0))
            );
            assert_eq!(s.source.file_position(joined.len()), None);
            let full = super::av2_point::check_source_copy(&s, &joined);
            for original in [&header, &fragment] {
                assert!(matches!(
                    write_sample(&s, full, original, &[], ExistingFile::Replace),
                    Err(AnalyzerError::ProtectedRecording)
                ));
            }
            let dest = dir.path().join(format!(
                "copy-{pictures}-{}.mp4",
                options.av2_complete_stream()
            ));
            assert_eq!(
                write_sample(&s, full, &dest, &[], ExistingFile::Reject).unwrap(),
                joined.len()
            );
            assert_eq!(std::fs::read(&dest).unwrap(), joined);
            let reopened = Inputs::open_file(&dest).unwrap();
            assert_eq!(reopened.presentation().displays().len(), pictures);
        }
    }
}

#[test]
fn selected_point_copy_finds_the_first_picture_in_full_and_partial_index_blocks() {
    let init = two_track_header(make_track(
        TrackHeaderBox::default_audio(2, 0),
        HandlerType::Audio,
        "Audio",
        *b"und",
        48_000,
        0,
        single_stbl(aac_entry(2, &[0x11, 0x90]), Vec::new(), 1024, 0),
    ));
    let audio = [(&[0x21, 0x10, 0x04, 0x60][..], 1024); 128];
    let key = [&DUAL[58..102], &DUAL[135..180]].concat();
    // Audio and video each add a config record. Put the first picture at
    // the end of a 128-record block, then inside the final partial block.
    for audio in [&audio[..125], &audio[..]] {
        let mut moof = fragment(1, 1, Some(0), audio);
        moof.trafs[0].tfhd.track_id = 2;
        let mut media = Vec::new();
        append_fragment(&mut media, moof, audio);
        append(&mut media, 2, 1, Some(3000), &[(&key, STEP)]);
        let s = paired(&init, &media, point("31:1:0"));
        let picture = s.frames.last().unwrap();
        assert_eq!(picture.index, audio.len() + 2);
        assert_eq!(picture.kind, FrameKind::VideoKey);
        assert_eq!(s.frames[picture.index - 1].kind, FrameKind::Config);
        let full = super::av2_point::check_source_copy(&s, &[&init[..], &media].concat());
        let plan = s.export_plan(full).unwrap();
        assert_eq!(plan.first_picture, Some(picture.id));
        assert_eq!(plan.first_damaged, None);
    }
}
