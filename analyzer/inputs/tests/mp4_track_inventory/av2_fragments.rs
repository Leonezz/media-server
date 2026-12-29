//! ISO/IEC 14496-12:2026 §8.8.12.1. The first SVT-AV2 fragment leaves a
//! picture pending. A closed key under a second sample description can
//! release that picture only if the track's decode timeline is continuous.

use std::collections::HashMap;

use super::*;
use analyzer_inputs::{
    AnalysisSession, ExportRange, Inputs, export_sample_bytes, presentation::PictureId,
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
    let movie = MovieBox {
        mvhd: MovieHeaderBox {
            next_track_id: 2,
            ..Default::default()
        },
        tracks: vec![make_track(
            TrackHeaderBox::default_video(1, 128, 96, 0),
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
    };
    build_mp4(&movie, &[]).to_vec()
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
    let mut moof = fragment(seq, slot, tfdt, samples);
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
    use analyzer_inputs::presentation::DisplayRelease;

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
    use analyzer_inputs::ingest::elementary::{FrameSyntax, assemblies};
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
