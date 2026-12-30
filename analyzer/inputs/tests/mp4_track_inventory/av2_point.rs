//! Annex F selection keeps AV2-ISOBMFF sample positions, syntax context and clocks.

use super::av2_export::{layered_bytes, sample_ids};
use super::*;
use analyzer_inputs::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ByteSource, ExportCapability, ExportRange,
    InputOptions, SubUnitId, export_sample_bytes, formats,
    ingest::elementary::{FrameSyntax, assemblies},
    presentation::DisplayRelease,
};
use codec_av2::{assembly::Av2AssemblyError, errors::Av2CodecError};
use mp4_formats::boxes::{
    Av2SampleEntryKind::{Au02, Av02},
    CompositionOffsetBox, CttsEntries, CttsEntryV1, SyncSampleBox,
};

const TIP: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
pub(super) const DUAL: &[u8] =
    include_bytes!("../../../../codec/av2/tests/data/avm-global-ops.obu");
const LONG: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-leading-t3.obu");

fn open(bytes: &Bytes, point: Option<&str>, complete: bool) -> AnalyzerResult<AnalysisSession> {
    let mut options = InputOptions::default();
    if let Some(id) = point {
        options = options.with_av2_operating_point(InputOptions::parse_av2_operating_point(id)?);
    }
    if complete {
        options = options.with_av2_complete_stream();
    }
    options.open_source(
        ByteSource::from_bytes("layers.mp4", bytes.clone()),
        formats::MP4,
    )
}

fn tail(entry: SampleEntry, samples: &[&[u8]], edit: impl FnOnce(&mut SampleTableBox)) -> Bytes {
    let mut movie = video_movie(entry, samples);
    let stbl = &mut movie.tracks[0].mdia.minf.stbl;
    stbl.stss = Some(SyncSampleBox {
        full_header: FullBoxHeader::new(0, 0),
        sample_numbers: vec![NonZeroU32::new(1).unwrap()],
    });
    edit(stbl);
    super::av2_alpha::file_with_samples(&movie, &[&samples.concat()])
}

pub(super) fn global_config() -> SampleEntry {
    av2_entry(Av02, [&[0, 5][..], &DUAL[2..58], &DUAL[102..135]].concat())
}

pub(super) const REORDER_OFFSETS: [i32; 12] =
    [0, 280, -40, -40, -40, -40, -40, -40, -40, 80, -40, -40];

pub(super) fn reordered_samples() -> (SampleEntry, Vec<&'static [u8]>) {
    // Local OPS 1, point 0 retains only M0/T0. The SH repeats on the
    // open key. Bind it once in av2C and keep the original coded tiles.
    let ops = [8, 0x48, 9, 0, 0, 2, 0, 0x44, 0x40];
    let config = av2_entry(Av02, [&[0, 1][..], &ops, &LONG[2..26]].concat());
    let mut samples = vec![&LONG[26..77], &LONG[103..208]];
    for w in [208, 255, 260, 269, 274, 307, 312, 327, 350, 366, 383].windows(2) {
        samples.push(&LONG[w[0] + 2..w[1]]);
    }
    (config, samples)
}

fn reordered() -> Bytes {
    reordered_with_offsets(REORDER_OFFSETS)
}

fn reordered_with_offsets(offsets: [i32; REORDER_OFFSETS.len()]) -> Bytes {
    let (config, samples) = reordered_samples();
    tail(config, &samples, |stbl| {
        stbl.ctts = Some(CompositionOffsetBox {
            full_header: FullBoxHeader::new(1, 0),
            entries: CttsEntries::V1(
                offsets
                    .map(|sample_offset| CttsEntryV1 {
                        sample_count: 1,
                        sample_offset,
                    })
                    .into(),
            ),
        });
    })
}

fn unselected_wire(
    all: &AnalysisSession,
    selected: &AnalysisSession,
    frame: usize,
    fields: &[(&str, SyntaxValue)],
) {
    let physical = &assemblies(all).unwrap().frames()[frame];
    let id = SubUnitId(physical.coded.start as u32);
    assert!(
        !assemblies(selected)
            .unwrap()
            .frames()
            .iter()
            .any(|f| f.coded == physical.coded)
    );
    let inspect = |s: &AnalysisSession| {
        let lineage = s.resolve_lineage(EntityAnchor::SubUnit(id));
        inspect_lineage_node(s, lineage.active_node().unwrap()).unwrap()
    };
    let view = inspect(selected);
    assert!(view.error_message.is_none() && view.tree.diagnostics.is_empty());
    assert_eq!(view.tree.nodes, inspect(all).tree.nodes);
    for (field, value) in fields {
        assert_eq!(&view.tree.find_by_path(field).unwrap().value, value);
    }
}

#[test]
fn local_and_global_points_keep_original_obus_clocks_and_configuration_sources() {
    let keys = [&DUAL[58..102], &DUAL[135..180]].concat();
    for (point, entry, bare, key, delta, tip, ops, keep) in [
        (
            "0:0:0",
            av2_entry(Av02, [&[0, 2][..], &TIP[2..42]].concat()),
            &TIP[42..86],
            &TIP[2..86],
            &TIP[88..113],
            &TIP[115..],
            &TIP[8..17],
            &[0][..],
        ),
        (
            "31:1:0",
            global_config(),
            &keys[..],
            &DUAL[2..180],
            &DUAL[182..233],
            &DUAL[235..],
            &DUAL[11..27],
            &[0, 2, 3][..],
        ),
    ] {
        // av02 may omit or repeat an exact av2C header. au02 carries
        // every declaration in-band. The same OPS is active in all TUs.
        for (description, first, external) in [
            (entry.clone(), bare, true),
            (entry, key, false),
            (av2_entry(Au02, vec![7, 255]), key, false),
        ] {
            let bytes = tail(description, &[first, delta, tip], |_| {});
            let all = open(&bytes, None, false).unwrap();
            let original = assemblies(&all).unwrap();
            assert_eq!(original.requested_av2_operating_point(), None);
            assert_eq!(original.frames().len(), 3 * (keep.len() + 1));
            assert_eq!(all.presentation().displays().len(), original.frames().len());
            for complete in [false, true] {
                let s = open(&bytes, Some(point), complete).unwrap();
                assert!(all.frames.iter().eq(s.frames.iter()));
                assert!(all.sub_units.iter().eq(s.sub_units.iter()));
                let index = assemblies(&s).unwrap();
                assert_eq!(
                    index.requested_av2_operating_point().unwrap().to_string(),
                    point
                );
                assert_eq!(index.av2_complete_stream(), complete);
                let ids = sample_ids(&s);
                let first = s.frame(ids[0]).unwrap();
                let declaration = s.mp4_av2_declaration(first.id).unwrap();
                assert!(
                    s.frame(declaration).unwrap().payload_range.start
                        > s.frame(ids[2]).unwrap().payload_range.end
                );
                for (i, &id) in ids.iter().enumerate() {
                    let record = s.frame(id).unwrap();
                    assert_eq!(
                        s.mp4_record(id).unwrap().status,
                        Mp4DescriptionStatus::Supported
                    );
                    let binding = index.av2_point_binding(record.sub_units[0]).unwrap();
                    let source = s.sub_unit(binding.source).unwrap();
                    assert_eq!(
                        source.frame_id,
                        if external { declaration } else { first.id }
                    );
                    assert_eq!(s.source.slice(source.byte_range.clone()).unwrap(), ops);
                    assert_eq!(binding.replay_start, first.sub_units[0]);
                    let original: Vec<_> = original.for_record(id).collect();
                    assert_eq!(index.for_record(id).count(), keep.len());
                    for (retained, &n) in index.for_record(id).zip(keep) {
                        let source = original[n];
                        assert_eq!(retained.coded, source.coded);
                        assert_eq!(retained.group, source.group);
                        let FrameSyntax::Av2 { sequence, .. } = retained.syntax else {
                            panic!()
                        };
                        assert_eq!(
                            s.sub_unit(sequence).unwrap().frame_id,
                            if external { declaration } else { first.id }
                        );
                    }
                    assert_eq!(record.pts_ms, 40 * i as i64);
                }
                let graph = s.presentation();
                assert_eq!(graph.displays().len(), 3 * keep.len());
                for (i, event) in graph.displays().iter().enumerate() {
                    assert_eq!(s.display_clock_record(event.id), Some(ids[i / keep.len()]));
                    assert_eq!(
                        s.display_time(event.id).unwrap().checked_micros().unwrap(),
                        (i / keep.len()) as i64 * 40_000
                    );
                }
                // The omitted X0/M1 inter picture must still use its original reference slots.
                unselected_wire(
                    &all,
                    &s,
                    keep.len() + 2,
                    &[
                        ("obu_mlayer_id", SyntaxValue::UInt(1)),
                        ("resolved_order_hint", SyntaxValue::Int(1)),
                    ],
                );
            }
        }
    }
}

#[test]
fn ten_filtered_samples_do_not_move_or_erase_the_last_implicit_output() {
    let bytes = reordered();
    let all = open(&bytes, None, true).unwrap();
    assert_eq!(assemblies(&all).unwrap().frames().len(), 17);
    assert_eq!(all.presentation().displays().len(), 12);
    for complete in [false, true] {
        let s = open(&bytes, Some("0:1:0"), complete).unwrap();
        assert!(s.frames.iter().eq(all.frames.iter()));
        assert!(s.sub_units.iter().eq(all.sub_units.iter()));
        let index = assemblies(&s).unwrap();
        let ids = sample_ids(&s);
        assert_eq!(ids.len(), 12);
        let start = s.frame(ids[0]).unwrap().sub_units[0];
        let binding = index.av2_point_binding(start).unwrap();
        let graph = s.presentation();
        assert_eq!(graph.pictures().len(), 4);
        for &id in &ids[2..] {
            let first = s.frame(id).unwrap().sub_units[0];
            assert_eq!(
                s.mp4_record(id).unwrap().status,
                Mp4DescriptionStatus::Supported
            );
            assert_eq!(index.av2_point_binding(first), Some(binding));
            assert_eq!(index.for_record(id).count(), 0);
            assert!(index.excluded_av2_sample(s.format, s.frame(id).unwrap()));
            assert_eq!(graph.has_display(id), Some(false));
            assert_eq!(
                graph.restart(id),
                analyzer_inputs::presentation::Restart::Unknown
            );
            assert_eq!(graph.displays_for_record(id).count(), 0);
        }
        // A filtered leading SEF names a slot refreshed only by filtered pictures.
        unselected_wire(
            &all,
            &s,
            7,
            &[
                ("frame_to_show_map_idx", SyntaxValue::UInt(3)),
                ("resolved_order_hint", SyntaxValue::Int(2)),
            ],
        );
        assert_eq!(graph.displays().len(), 1 + usize::from(complete));
        assert_eq!(graph.displays()[0].target.unwrap().0, 1);
        if complete {
            let end = &graph.displays()[1];
            assert_eq!(end.target.unwrap().0, 3);
            assert_eq!(end.release, DisplayRelease::EndOfBitstream);
            assert_eq!(graph.action(end.trigger).unwrap().record, ids[1]);
            assert_eq!(s.display_clock_record(end.id), Some(ids[1]));
            assert_eq!(
                s.display_time(end.id).unwrap().checked_micros(),
                Some(320_000)
            );
        }
    }
}

pub(super) fn narrow_global_key() -> Vec<u8> {
    // Same global OPS id, but select only M0 in both streams.
    let mut key = DUAL[2..180].to_vec();
    key[22..24].copy_from_slice(&[8, 0x80]);
    key
}

pub(super) fn missing_global_point() -> Vec<u8> {
    [&DUAL[2..11], &DUAL[27..180]].concat()
}

#[test]
fn sync_points_restart_with_the_current_external_bank_but_not_an_inherited_in_band_set() {
    let keys = [&DUAL[58..102], &DUAL[135..180]].concat();
    let local_without_ops = [&TIP[2..8], &TIP[17..86]].concat();
    let global_without_ops = missing_global_point();
    for (point, config, bare, full, without_ops, delta, tip) in [
        (
            "0:0:0",
            av2_entry(Av02, [&[0, 2][..], &TIP[2..42]].concat()),
            &TIP[42..86],
            &TIP[2..86],
            &local_without_ops[..],
            &TIP[88..113],
            &TIP[115..],
        ),
        (
            "31:1:0",
            global_config(),
            &keys[..],
            &DUAL[2..180],
            &global_without_ops,
            &DUAL[182..233],
            &DUAL[235..],
        ),
    ] {
        // AV2-ISOBMFF §§3.3.2, 3.3.5. Three closed keys, then two dependent
        // samples. A repeated OBU has a new physical origin. A set omitted
        // in au02 can still be needed to reconstruct the requested point.
        for (entry, keys, anchors, carriers) in [
            (
                config,
                [bare, full, bare],
                [0, 1, 2, 2, 2],
                [None, Some(1), None, None, None],
            ),
            (
                av2_entry(Au02, vec![7, 255]),
                [full, without_ops, full],
                [0, 0, 2, 2, 2],
                [Some(0), Some(0), Some(2), Some(2), Some(2)],
            ),
        ] {
            let samples = [keys[0], keys[1], keys[2], delta, tip];
            let bytes = tail(entry, &samples, |table| {
                table.stss.as_mut().unwrap().sample_numbers =
                    (1..=3).map(|n| NonZeroU32::new(n).unwrap()).collect();
            });
            for complete in [false, true] {
                let s = open(&bytes, Some(point), complete).unwrap();
                let index = assemblies(&s).unwrap();
                let ids = sample_ids(&s);
                assert_eq!(ids.len(), samples.len());
                let first = |n: usize| s.frame(ids[n]).unwrap().sub_units[0];
                for (i, (anchor, carrier)) in anchors.into_iter().zip(carriers).enumerate() {
                    let binding = index.av2_point_binding(first(i)).unwrap();
                    let owner = carrier
                        .map(|n: usize| ids[n])
                        .unwrap_or_else(|| s.mp4_av2_declaration(ids[i]).unwrap());
                    assert_eq!(s.sub_unit(binding.source).unwrap().frame_id, owner);
                    assert_eq!(binding.replay_start, first(anchor), "{point} {i}");
                }
            }
        }
    }
}

fn switched(first: SampleEntry, key: &[u8], middle: &[u8]) -> Bytes {
    layered_bytes(first, &[key, middle, key], &[1, 2, 3], |table| {
        table.stsd.entries.push(av2_entry(Au02, vec![7, 255]));
        table.stsc.entries = [1, 2, 1]
            .into_iter()
            .enumerate()
            .map(|(i, slot)| StscEntry {
                first_chunk: NonZeroU32::new(i as u32 + 1).unwrap(),
                samples_per_chunk: 1,
                sample_description_index: NonZeroU32::new(slot).unwrap(),
            })
            .collect();
        table.stco.offsets = vec![0, key.len() as u64, (key.len() + middle.len()) as u64];
    })
}

#[test]
fn returning_to_an_entry_rebinds_the_declared_bank_and_restarts_at_the_actual_sample() {
    let key = [&DUAL[58..102], &DUAL[135..180]].concat();
    let narrow = narrow_global_key();
    for (entry, first, external) in [
        (global_config(), &key[..], true),
        (av2_entry(Au02, vec![7, 255]), &DUAL[2..180], false),
    ] {
        let data = switched(entry, first, &narrow);
        for complete in [false, true] {
            let s = open(&data, Some("31:1:0"), complete).unwrap();
            let index = assemblies(&s).unwrap();
            let ids = sample_ids(&s);
            assert_eq!(s.presentation().displays().len(), 8);
            // Reusing the same stsd slot still installs a fresh declaration.
            assert_ne!(s.mp4_av2_declaration(ids[0]), s.mp4_av2_declaration(ids[2]));
            for (i, id) in ids.into_iter().enumerate() {
                assert_eq!(s.mp4_description(id).unwrap().index, [1, 2, 1][i]);
                assert_eq!(index.for_record(id).count(), [3, 2, 3][i]);
                let first = s.frame(id).unwrap().sub_units[0];
                let binding = index.av2_point_binding(first).unwrap();
                assert_eq!(binding.replay_start, first);
                let owner = if external && i != 1 {
                    s.mp4_av2_declaration(id).unwrap()
                } else {
                    id
                };
                let source = s.sub_unit(binding.source).unwrap();
                assert_eq!(source.frame_id, owner);
                let ops = if i == 1 {
                    &narrow[9..25]
                } else {
                    &DUAL[11..27]
                };
                assert_eq!(s.source.slice(source.byte_range.clone()).unwrap(), ops);
            }
        }
    }
}

#[test]
fn a_new_slot_cannot_inherit_an_undeclared_point_even_with_identical_au2c() {
    let missing = missing_global_point();
    let data = switched(av2_entry(Au02, vec![7, 255]), &DUAL[2..180], &missing);
    for complete in [false, true] {
        let all = open(&data, None, complete).unwrap();
        assert_eq!(all.presentation().displays().len(), 12);
        let middle = all.frame(sample_ids(&all)[1]).unwrap();
        let err = open(&data, Some("31:1:0"), complete).unwrap_err();
        assert!(matches!(err, AnalyzerError::InvalidRecord(_)));
        assert!(matches!(
            yams_diagnostics::find_source::<Av2CodecError>(&err),
            Some(Av2CodecError::Assembly {
                offset,
                problem: Av2AssemblyError::MissingOperatingPoint { x: 31, id: 1, index: 0 },
            }) if *offset == middle.payload_range.start
        ));
    }
}

#[test]
fn explicit_selection_requires_an_av2_track() {
    let avc = video_bytes(avc_entry(), &[&len_prefixed_idr()], |_| {});
    let all = open(&avc, None, false).unwrap();
    assert_eq!(sample_ids(&all).len(), 1);
    for complete in [false, true] {
        assert!(matches!(
            open(&avc, Some("0:0:0"), complete),
            Err(AnalyzerError::UnsupportedFormat(_))
        ));
    }
}

pub(super) fn check_source_copy(s: &AnalysisSession, bytes: &[u8]) -> ExportRange {
    use analyzer_inputs::{ExportTarget, ExportTracks};
    let range = |start_frame, end_frame, snap_to_gop_idr| ExportRange {
        start_frame,
        end_frame,
        snap_to_gop_idr,
    };
    let end = s.frames.len() - 1;
    let whole = range(0, end, false);
    let video = s.mp4_av2_tracks().next().unwrap().id;
    for request in [
        range(1, end, false).into(),
        range(1, end, true).into(),
        range(0, end - 1, false).into(),
        whole.with_tracks(ExportTracks {
            video: Some(video),
            audio: None,
        }),
    ] {
        assert!(
            matches!(s.export_plan(request), Err(AnalyzerError::InvalidRange(_))),
            "{request:?}"
        );
        assert!(export_sample_bytes(s, request).is_err(), "{request:?}");
    }
    // These source-only fixtures have either a filtered TU, a trimmed
    // timeline, or an av2C with local headers for different X layers.
    let stream = whole.av2_annex_b(video);
    assert!(s.export_plan(stream).is_err());
    assert!(export_sample_bytes(s, stream).is_err());
    assert_eq!(s.export_capability(), ExportCapability::Original);
    for request in [whole, range(0, end, true)] {
        let plan = s.export_plan(request).unwrap();
        assert_eq!(plan.target, ExportTarget::Source);
        assert_eq!(plan.output, whole);
        assert_eq!(plan.total_bytes, bytes.len());
        assert_eq!(export_sample_bytes(s, request).unwrap().as_ref(), bytes);
    }
    whole
}

#[test]
fn adjacent_video_edits_preserve_the_full_and_selected_av2_timelines() {
    use mp4_adapter::timeline::compute_edit_shift_ns;
    use mp4_formats::boxes::{EditBox, EditListBox, EditListEntry};

    let keys = [&DUAL[58..102], &DUAL[135..180]].concat();
    let samples = [&keys[..], &DUAL[182..233], &DUAL[235..]];
    let mut movie = video_movie(global_config(), &samples);
    movie.mvhd.timescale = NonZeroU32::new(1000).unwrap();
    movie.mvhd.duration = 76;
    let track = &mut movie.tracks[0];
    track.tkhd.duration = 76;
    track.mdia.mdhd.timescale = NonZeroU32::new(90_000).unwrap();
    track.mdia.mdhd.duration = 10_800;
    let table = &mut track.mdia.minf.stbl;
    table.stts.entries[0].sample_delta = 3600;
    table.stss = Some(SyncSampleBox {
        full_header: FullBoxHeader::new(0, 0),
        sample_numbers: vec![NonZeroU32::new(1).unwrap()],
    });
    // Trim 20 ms from the first sample and 34 ms from the last. The
    // join at media time 43 ms falls inside the second sample.
    track.edts = Some(EditBox {
        elst: Some(EditListBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: [(10, -1), (23, 1800), (43, 3870)]
                .map(|(segment_duration, media_time)| EditListEntry {
                    segment_duration,
                    media_time,
                    media_rate_integer: 1,
                    media_rate_fraction: 0,
                })
                .to_vec(),
        }),
    });
    assert_eq!(
        compute_edit_shift_ns(track, movie.mvhd.timescale),
        -10_000_000
    );
    let bytes = super::av2_alpha::file_with_samples(&movie, &[&samples.concat()]);
    let check = |s: &AnalysisSession, layers: usize, delay: i64| {
        let ids = sample_ids(s);
        assert_eq!(ids.len(), 3);
        for (i, &id) in ids.iter().enumerate() {
            assert_eq!(s.frame(id).unwrap().duration_ms, Some([20, 40, 6][i]));
            assert_eq!(
                s.mp4_record(id).unwrap().clock().unwrap().pts(),
                i as i128 * 3600
            );
        }
        let events = s.presentation().displays();
        assert_eq!(events.len(), 3 * layers, "{:?}", s.diagnostics);
        for (i, display) in events.iter().enumerate() {
            assert_eq!(
                s.display_time(display.id).unwrap().checked_micros(),
                Some(delay + [0, 20_000, 60_000][i / layers])
            );
        }
    };
    let selected = open(&bytes, Some("31:1:0"), true).unwrap();
    check(&selected, 3, 10_000);
    let whole = check_source_copy(&selected, &bytes);
    let all = open(&bytes, None, false).unwrap();
    check(&all, 4, 10_000);
    // A video-only clip rebases the first visible instant to zero.
    let remuxed = export_sample_bytes(&all, whole).unwrap();
    check(&open(&remuxed, None, false).unwrap(), 4, 0);
    check(&open(&remuxed, Some("31:1:0"), true).unwrap(), 3, 0);
}

#[test]
fn selected_point_preserves_the_original_movie_including_filtered_samples_and_trailing_moov() {
    let bytes = reordered();
    let normal = open(&bytes, None, false).unwrap();
    assert_eq!(normal.export_capability(), ExportCapability::Remux);
    for complete in [false, true] {
        let selected = open(&bytes, Some("0:1:0"), complete).unwrap();
        let whole = check_source_copy(&selected, &bytes);
        assert!(normal.export_plan(whole).unwrap().is_remux());
        assert!(export_sample_bytes(&normal, whole.av2_annex_b(TrackId(0))).is_ok());
    }
}

fn selected_stream(s: &AnalysisSession, track: TrackId) -> analyzer_inputs::ExportRequest {
    ExportRange {
        start_frame: 0,
        end_frame: s.frames.len() - 1,
        snap_to_gop_idr: true,
    }
    .av2_annex_b(track)
}

#[test]
fn selected_annex_b_restores_av2c_or_in_band_headers_before_applying_the_point() {
    let config = av2_entry(Av02, [&[0, 2][..], &TIP[2..42]].concat());
    let local = [&TIP[..74], &TIP[86..100], &TIP[113..122]].concat();
    let global = [&DUAL[..90], &DUAL[102..194], &DUAL[207..242], &DUAL[250..]].concat();
    let ib = av2_entry(Au02, vec![7, 255]);
    for (point, entry, samples, expected) in [
        (
            "0:0:0",
            config.clone(),
            [&TIP[42..86], &TIP[88..113], &TIP[115..]],
            &local,
        ),
        (
            "0:0:0",
            config,
            [&TIP[2..86], &TIP[88..113], &TIP[115..]],
            &local,
        ),
        (
            "0:0:0",
            ib.clone(),
            [&TIP[2..86], &TIP[88..113], &TIP[115..]],
            &local,
        ),
        (
            "31:1:0",
            ib,
            [&DUAL[2..180], &DUAL[182..233], &DUAL[235..]],
            &global,
        ),
    ] {
        let bytes = tail(entry, &samples, |_| {});
        let s = open(&bytes, Some(point), true).unwrap();
        let track = s.tracks[0].id;
        let whole = selected_stream(&s, track);
        let plan = s.export_plan(whole).unwrap();
        let ids = sample_ids(&s);
        assert_eq!(plan.first_picture, Some(ids[0]));
        assert_eq!(
            plan.configurations(),
            &[s.mp4_av2_declaration(ids[0]).unwrap()]
        );
        assert_eq!(plan.total_bytes, expected.len());
        let out = export_sample_bytes(&s, whole).unwrap();
        assert_eq!(&out[..], expected);
        let plain = InputOptions::default()
            .with_av2_complete_stream()
            .open_source(ByteSource::from_bytes("point.obu", out), formats::AV2_OBU)
            .unwrap();
        assert_eq!(
            plain.presentation().displays().len(),
            s.presentation().displays().len()
        );
        assert_eq!(export_sample_bytes(&s, whole.range).unwrap(), bytes);
        let mut media = whole;
        media.range.start_frame = ids[0].0 as usize;
        assert_eq!(export_sample_bytes(&s, media).unwrap().as_ref(), expected);
        let mut cut = media;
        cut.range.start_frame += 1;
        assert!(s.export_plan(cut).is_err());
        assert!(export_sample_bytes(&s, cut).is_err());
        // A complete prefix with no pending display may omit the final
        // TIP. The physical entry can be after mdat and outside the range.
        for mut prefix in [whole, media] {
            prefix.range.end_frame = ids[1].0 as usize;
            let two = if point == "0:0:0" {
                &local[..88]
            } else {
                &global[..208]
            };
            assert_eq!(s.export_plan(prefix).unwrap().total_bytes, two.len());
            assert_eq!(export_sample_bytes(&s, prefix).unwrap().as_ref(), two);
            assert!(s.export_plan(prefix.range).is_err());
        }
        // Every original sample is still checked, even beyond the cut.
        let mut damaged = bytes.to_vec();
        damaged[s.frame(ids[2]).unwrap().payload_range.start] = 0;
        assert!(open(&damaged.into(), Some(point), true).is_err());
        let incomplete = open(&bytes, Some(point), false).unwrap();
        assert!(incomplete.export_plan(whole).is_err());
        assert_eq!(
            export_sample_bytes(&incomplete, whole.range).unwrap(),
            bytes
        );
    }
}

#[test]
fn selected_annex_b_suffix_uses_only_its_current_declaration_and_in_band_origins() {
    let config = av2_entry(Av02, [&[0, 2][..], &TIP[2..42]].concat());
    let bare = &TIP[42..86];
    let full = &TIP[2..86];
    let without_ops = [&TIP[2..8], &TIP[17..86]].concat();
    // The first sample also declares OPS 1. The third redefines OPS 0
    // and has no dependency on the other, still remembered point.
    let extra = [
        &TIP[2..8],
        &[8, 0x48, 9, 0, 0, 2, 0, 0x44, 0x40],
        &TIP[8..86],
    ]
    .concat();
    let expected = [&TIP[..74], &TIP[86..100], &TIP[113..122]].concat();
    for (entry, key, second, third, external) in [
        (config.clone(), bare, full, bare, true),
        (
            av2_entry(Au02, vec![7, 255]),
            &extra[..],
            &without_ops[..],
            full,
            false,
        ),
    ] {
        let data = tail(
            entry,
            &[key, second, third, &TIP[88..113], &TIP[115..]],
            |table| {
                table.stss.as_mut().unwrap().sample_numbers =
                    (1..=3).map(|n| NonZeroU32::new(n).unwrap()).collect();
            },
        );
        let s = open(&data, Some("0:0:0"), true).unwrap();
        let ids = sample_ids(&s);
        let mut cut = selected_stream(&s, TrackId(0));
        cut.range.start_frame = ids[2].0 as usize;
        let declaration = s.mp4_av2_declaration(ids[2]).unwrap();
        assert!(
            s.frame(declaration).unwrap().payload_range.start
                > s.frame(ids[2]).unwrap().payload_range.end
        );
        let plan = s.export_plan(cut).unwrap();
        assert_eq!(plan.output.start_frame, cut.range.start_frame);
        assert_eq!(plan.first_picture, Some(ids[2]));
        assert_eq!(plan.configurations(), &[declaration]);
        assert_eq!(plan.total_bytes, expected.len());
        assert_eq!(export_sample_bytes(&s, cut).unwrap().as_ref(), expected);
        assert!(s.export_plan(cut.range).is_err());
        // A bare au02 key still borrows the OPS from sample 1. An av02
        // copy has its own carrier and is stripped once during reconstruction.
        cut.range.start_frame = ids[1].0 as usize;
        if external {
            assert_eq!(
                export_sample_bytes(&s, cut).unwrap().as_ref(),
                [&TIP[..74], &expected].concat()
            );
        } else {
            assert!(matches!(
                s.export_plan(cut),
                Err(AnalyzerError::InvalidRange(_))
            ));
        }
        cut.range.start_frame = ids[3].0 as usize;
        assert!(matches!(
            s.export_plan(cut),
            Err(AnalyzerError::InvalidRange(_))
        ));
        cut.range.start_frame = ids[2].0 as usize;
        cut.range.end_frame = ids[3].0 as usize;
        assert_eq!(s.export_plan(cut).unwrap().configurations(), &[declaration]);
        assert_eq!(
            export_sample_bytes(&s, cut).unwrap().as_ref(),
            &expected[..88]
        );
    }

    // Slot 1 returns after a different physical sample description.
    let data = switched(config, bare, full);
    let s = open(&data, Some("0:0:0"), true).unwrap();
    let ids = sample_ids(&s);
    let mut cut = selected_stream(&s, TrackId(0));
    cut.range.start_frame = ids[1].0 as usize;
    assert!(matches!(
        s.export_plan(cut),
        Err(AnalyzerError::InvalidRange(_))
    ));
    cut.range.start_frame = ids[2].0 as usize;
    let current = s.mp4_av2_declaration(ids[2]).unwrap();
    assert_ne!(Some(current), s.mp4_av2_declaration(ids[0]));
    assert_eq!(s.export_plan(cut).unwrap().configurations(), &[current]);
    assert_eq!(export_sample_bytes(&s, cut).unwrap().as_ref(), &TIP[..74]);
    // A return to the first slot must not retroactively change the
    // configuration of a complete interval in either earlier slot.
    for &id in &ids[..2] {
        cut.range.start_frame = id.0 as usize;
        cut.range.end_frame = id.0 as usize;
        assert_eq!(
            s.export_plan(cut).unwrap().configurations(),
            &[s.mp4_av2_declaration(id).unwrap()]
        );
        assert_eq!(export_sample_bytes(&s, cut).unwrap().as_ref(), &TIP[..74]);
    }
}

#[test]
fn selected_annex_b_suffix_checks_sparse_au02_keys_in_sample_order() {
    // §3.3.5 concerns the layers present in the sample. Neither sparse
    // key can discard the absent peer's history in continuous playback.
    let x0 = &DUAL[2..102];
    let x1 = [&DUAL[2..27], &DUAL[102..180]].concat();
    for (first, second) in [(x0, &x1[..]), (&x1, x0)] {
        let samples = [&DUAL[2..180], first, second, &DUAL[182..233], &DUAL[235..]];
        let bytes = layered_bytes(av2_entry(Au02, vec![7, 255]), &samples, &[1, 2, 3], |_| {});
        let s = open(&bytes, Some("31:1:0"), true).unwrap();
        let ids = sample_ids(&s);
        let mut cut = selected_stream(&s, TrackId(0));
        cut.range.start_frame = ids[1].0 as usize;
        let start = s.frame(ids[1]).unwrap().sub_units[0];
        let binding = assemblies(&s).unwrap().av2_point_binding(start).unwrap();
        assert!(binding.replay_start < start && binding.source >= start);
        let plan = s.export_plan(cut).unwrap();
        assert_eq!(plan.first_picture, Some(ids[1]));
        assert_eq!(plan.output.start_frame, cut.range.start_frame);
        let all = export_sample_bytes(&s, selected_stream(&s, TrackId(0))).unwrap();
        let first_tu = [&DUAL[..90], &DUAL[102..180]].concat();
        assert_eq!(
            export_sample_bytes(&s, cut).unwrap().as_ref(),
            all.strip_prefix(first_tu.as_slice()).unwrap()
        );
        // Starting one key later loses the other stream's actual producer.
        cut.range.start_frame = ids[2].0 as usize;
        assert!(matches!(
            s.export_plan(cut),
            Err(AnalyzerError::InvalidRange(_))
        ));
        assert!(export_sample_bytes(&s, cut).is_err());
    }
}

#[test]
fn selected_annex_b_suffix_checks_pending_output_before_a_sync_sample() {
    let pending = include_bytes!("../../../../codec/av2/tests/data/avm-order-projection.obu");
    let key = [&TIP[8..17], &pending[2..170]].concat();
    let mut entry = av2_entry(Au02, vec![7, 255]);
    let SampleEntry::Av2 { visual, .. } = &mut entry else {
        unreachable!()
    };
    *visual = VisualSampleEntryHeader::new(96, 64);
    let data = layered_bytes(
        entry.clone(),
        &[&key, &pending[172..200], &key],
        &[1, 3],
        |_| {},
    );
    let s = open(&data, Some("0:0:0"), true).unwrap();
    let ids = sample_ids(&s);
    let mut req = selected_stream(&s, TrackId(0));
    let all = export_sample_bytes(&s, req).unwrap();
    assert_eq!(
        all.as_ref(),
        [&TIP[..2], &key, &pending[170..200], &TIP[..2], &key].concat()
    );
    req.range.start_frame = ids[2].0 as usize;
    assert!(
        matches!(s.export_plan(req), Err(AnalyzerError::InvalidRange(reason)) if reason.contains("display"))
    );
    req.range.start_frame = 0;
    req.range.end_frame = ids[1].0 as usize;
    assert!(
        matches!(s.export_plan(req), Err(AnalyzerError::InvalidRange(reason)) if reason.contains("display"))
    );
    assert!(export_sample_bytes(&s, req).is_err());

    // The identical two samples at the true end of a different source
    // retain their terminal release, including after a cold start.
    let data = layered_bytes(entry, &[&key, &key, &pending[172..200]], &[1, 2], |_| {});
    let s = open(&data, Some("0:0:0"), true).unwrap();
    let mut tail = selected_stream(&s, TrackId(0));
    tail.range.start_frame = sample_ids(&s)[1].0 as usize;
    assert_eq!(
        s.presentation().displays().last().unwrap().release,
        DisplayRelease::EndOfBitstream
    );
    assert_eq!(
        export_sample_bytes(&s, tail).unwrap().as_ref(),
        [&TIP[..2], &key, &pending[170..200]].concat()
    );
}

#[test]
fn selected_annex_b_rejects_invalid_standalone_layouts_and_lost_metadata() {
    use mp4_formats::boxes::ContentLightLevelBox;
    let ib = av2_entry(Au02, vec![7, 255]);
    let mut hdr = ib.clone();
    let SampleEntry::Av2 { visual_ext, .. } = &mut hdr else {
        unreachable!()
    };
    visual_ext.clli = Some(ContentLightLevelBox {
        max_content_light_level: 1200,
        max_pic_average_light_level: 400,
    });
    let headers = [&DUAL[58..102], &DUAL[135..180]].concat();
    // A suffix on M1 cancels the M0 declaration before the next sample.
    let cancelled = [
        &TIP[2..42],
        &[6, 0x20, 0x21, 3, 0x41, 7, 0x80],
        &TIP[42..86],
        &[5, 0xa0, 32, 0x88, 3, 0x80],
    ]
    .concat();
    let cases = [
        (
            "0:0:0",
            tail(
                ib.clone(),
                &[&cancelled, &TIP[88..113], &TIP[115..]],
                |_| {},
            ),
            "metadata",
        ),
        (
            "31:1:0",
            tail(global_config(), &[&headers], |_| {}),
            "local headers",
        ),
        (
            "31:1:0",
            switched(ib, &DUAL[2..180], &narrow_global_key()),
            "one sample entry",
        ),
        ("0:0:0", tail(hdr, &[&TIP[2..86]], |_| {}), "HDR CLL"),
        ("0:1:0", reordered(), "empty temporal unit"),
        (
            "0:0:0",
            Bytes::from_static(include_bytes!("../av2-alpha-embedded.mp4")),
            "opacity",
        ),
    ];
    for (point, bytes, why) in cases {
        let s = open(&bytes, Some(point), true).unwrap();
        let request = selected_stream(&s, s.tracks[0].id);
        use std::error::Error;
        let err = match s.export_plan(request).unwrap_err() {
            AnalyzerError::Container(context) => context.source().unwrap().to_string(),
            error => error.to_string(),
        };
        assert!(err.contains(why), "{why}: {err}");
        assert!(export_sample_bytes(&s, request).is_err());
        assert_eq!(export_sample_bytes(&s, request.range).unwrap(), bytes);
    }
}

#[test]
fn selected_annex_b_carries_the_direct_container_colour_in_a_ci_obu() {
    use mp4_formats::boxes::{ColourInformationBox, ColourType};
    let mut entry = av2_entry(Au02, vec![7, 255]);
    let SampleEntry::Av2 { visual_ext, .. } = &mut entry else {
        unreachable!()
    };
    visual_ext.colr = Some(ColourInformationBox {
        colour_type: ColourType::Nclx {
            colour_primaries: 1,
            transfer_characteristics: 1,
            matrix_coefficients: 1,
            full_range_flag: true,
        },
    });
    let bytes = tail(entry, &[&TIP[2..74], &TIP[88..100], &TIP[115..122]], |_| {});
    let s = open(&bytes, Some("0:0:0"), true).unwrap();
    let raw = export_sample_bytes(&s, selected_stream(&s, s.tracks[0].id)).unwrap();
    let plain = InputOptions::default()
        .with_av2_complete_stream()
        .open_source(ByteSource::from_bytes("colour.obu", raw), formats::AV2_OBU)
        .unwrap();
    let frames = assemblies(&plain).unwrap().frames();
    assert_eq!(frames.len(), 3);
    for picture in frames {
        let FrameSyntax::Av2 {
            content: Some(_),
            color: Some(c),
            ..
        } = picture.syntax
        else {
            panic!("missing CI")
        };
        assert_eq!(
            analyzer_inputs::av2_signal(c),
            analyzer_inputs::VideoColor::new(1, 1, 1, true)
        );
    }
}

#[test]
fn temporal_points_belong_to_the_selected_outputs_and_keep_their_mdat_offsets() {
    use mp4_adapter::errors::Mp4AdapterError;
    // AVM 1.0.0. OPS 0 is M0 only, OPS 1 includes both M0 and M1.
    // Both sets apply to the same sequence and the next inter pictures.
    let both = [9, 0x48, 9, 0, 0, 3, 0, 0xc4, 0x40, 0x40];
    let config = [&TIP[2..17], &both, &TIP[17..42]].concat();
    let key = [&config[..], &TIP[42..86]].concat();
    let av02 = av2_entry(Av02, [&[0, 3][..], &config].concat());
    for (entry, first) in [
        (av02.clone(), &TIP[42..86]),
        (av02, &key[..]),
        (av2_entry(Au02, vec![7, 255]), &key[..]),
    ] {
        for ticks in [2, 3] {
            let m1 = [6, 0xa0, 0x20, 0x22, 9, ticks, 0x80];
            let next = [
                &[5, 0x20, 0x22, 9, 2, 0x80][..],
                &TIP[88..100],
                &m1,
                &TIP[100..113],
            ]
            .concat();
            let bytes = tail(entry.clone(), &[first, &next], |_| {});
            // The source sample is a single instant even without a CI timing grid.
            let full = open(&bytes, None, false).unwrap();
            let id = sample_ids(&full)[1];
            let sample = full.frame(id).unwrap();
            let offset = sample.payload_range.start + 23;
            let index = assemblies(&full).unwrap();
            let coded = index.for_record(id).nth(1).unwrap().coded.start;
            let m = &index.av2_metadata(full.sub_units[coded].id).unwrap().active[0];
            assert_eq!(m.payload, Some(offset..offset + 1));
            assert_eq!(m.obu, sample.sub_units[2]);
            assert_eq!(bytes[offset], ticks);
            let clash = ticks != 2;
            assert_eq!(sample.is_corrupted, clash);
            let fault = full
                .diagnostics
                .iter()
                .find(|i| i.code == "MP4_AV2_SAMPLE_CLOCK");
            assert_eq!(fault.is_some(), clash);
            if let Some(fault) = fault {
                assert_eq!(fault.frame_id, Some(id));
                assert_eq!(
                    full.mp4_box_type(fault.packet_id.unwrap()),
                    Some(FourCC::MDAT.0)
                );
                assert!(
                    fault.detail.contains(&format!("offset={offset}")),
                    "{fault:?}"
                );
            }
            for point in [None, Some("0:1:0")] {
                let strict = open(&bytes, point, true);
                if clash {
                    let error = strict.unwrap_err();
                    assert!(
                        matches!(
                            yams_diagnostics::find_source::<Mp4AdapterError>(&error),
                            Some(Mp4AdapterError::Av2TemporalPointConflict { offset: pos })
                                if *pos == offset
                        ),
                        "{error:?}"
                    );
                } else {
                    assert_eq!(strict.unwrap().presentation().displays().len(), 4);
                }
            }
            for complete in [false, true] {
                let selected = open(&bytes, Some("0:0:0"), complete).unwrap();
                assert_eq!(selected.presentation().displays().len(), 2);
                assert!(selected.sub_units.iter().eq(full.sub_units.iter()));
                assert!(!selected.frame(id).unwrap().is_corrupted);
                assert!(
                    !selected
                        .diagnostics
                        .iter()
                        .any(|d| d.code == "MP4_AV2_SAMPLE_CLOCK")
                );
            }
        }
    }
}

#[test]
fn an_empty_projection_still_checks_the_original_av2_composition_offset() {
    use mp4_adapter::errors::Mp4AdapterError;
    let mut offsets = REORDER_OFFSETS;
    // OPS 1 filters the last ten samples, including this leading picture.
    offsets[2] = i32::MIN;
    let bytes = reordered_with_offsets(offsets);
    for complete in [false, true] {
        let error = open(&bytes, Some("0:1:0"), complete).unwrap_err();
        assert!(
            matches!(
                yams_diagnostics::find_source::<Mp4AdapterError>(&error),
                Some(Mp4AdapterError::InvalidSampleTable(message))
                    if message.contains("non-output marker")
            ),
            "{error:?}"
        );
    }
}
