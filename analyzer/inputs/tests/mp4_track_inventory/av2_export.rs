//! A clip starts at a selected sample. Its physical parameter sources
//! must remain available when the result is opened on its own.

use super::*;
use analyzer_inputs::presentation::AuxiliaryPlane;
use analyzer_inputs::{ExportRange, FrameId, Inputs, export_sample_bytes};
use codec_av2::lcr::Av2LcrAuxiliaryType as Auxiliary;
use mp4_formats::boxes::{
    Av2SampleEntryKind::{self, Au02, Av02},
    ColourInformationBox, ColourType,
};

const IVF: &[u8] = include_bytes!("../svt-av2.ivf");
const FULL_709: &[u8] = &[9, 0x48, 9, 0, 4, 3, 0x30, 4, 0x40, 0x40];

#[test]
fn annex_b_preview_can_stop_between_samples_and_be_retried() {
    use analyzer_inputs::{AnalyzerError, MovieInventory};
    let key = &IVF[46..286];
    let s = single_video_file(entry(Au02, false), &[key, key, key]);
    let mut tracks = s.mp4_av2_tracks();
    let id = tracks.next().unwrap().id;
    assert!(tracks.next().is_none());
    let request = ExportRange {
        start_frame: 0,
        end_frame: s.frames.len() - 1,
        snap_to_gop_idr: true,
    }
    .av2_annex_b(id);
    let mut remaining = 0;
    let plan = s
        .export_plan_with_cancel(request, || {
            remaining += 1;
            false
        })
        .unwrap();
    assert!(remaining >= 4);
    let result = s.export_plan_with_cancel(request, || {
        remaining -= 1;
        remaining == 0
    });
    assert!(matches!(result, Err(AnalyzerError::Cancelled)));
    assert_eq!(s.export_plan(request).unwrap(), plan);
    assert_eq!(
        export_sample_bytes(&s, request).unwrap().len(),
        plan.total_bytes
    );
}

fn entry(kind: Av2SampleEntryKind, nclx: bool) -> SampleEntry {
    let config = match kind {
        Av02 => [&[0, 0][..], &IVF[46..68]].concat(),
        Au02 => vec![0, 0],
    };
    let mut entry = av2_entry(kind, config);
    let SampleEntry::Av2 {
        visual, visual_ext, ..
    } = &mut entry
    else {
        unreachable!()
    };
    *visual = VisualSampleEntryHeader::new(128, 96);
    visual_ext.colr = nclx.then_some(ColourInformationBox {
        colour_type: ColourType::Nclx {
            colour_primaries: 1,
            transfer_characteristics: 1,
            matrix_coefficients: 1,
            full_range_flag: true,
        },
    });
    entry
}

fn third_in_new_description(stbl: &mut SampleTableBox) {
    stbl.stsc.entries[0].samples_per_chunk = 1;
    stbl.stsc.entries.push(StscEntry {
        first_chunk: NonZeroU32::new(3).unwrap(),
        samples_per_chunk: 1,
        sample_description_index: NonZeroU32::new(2).unwrap(),
    });
    let mut offset = 0;
    stbl.stco.offsets.clear();
    for index in 0..stbl.stsz.sample_count() {
        stbl.stco.offsets.push(offset);
        offset += u64::from(stbl.stsz.size_at(index as usize).unwrap());
    }
}

#[test]
fn alignment_does_not_rewind_a_description_only_selection() {
    let s = video_file(
        entry(Av02, false),
        &[&IVF[68..286], &IVF[300..530], &IVF[46..286]],
        |stbl| {
            stbl.stsd.entries.push(entry(Au02, false));
            third_in_new_description(stbl);
        },
    );
    let track = s.tracks[0].id;
    assert!(s.frames.iter().map(|f| f.kind).eq([
        FrameKind::Config,
        FrameKind::VideoKey,
        FrameKind::VideoDelta,
        FrameKind::Config,
        FrameKind::Config,
        FrameKind::VideoKey,
    ]));
    for start_frame in [3, 4] {
        let config = ExportRange {
            start_frame,
            end_frame: 4,
            snap_to_gop_idr: true,
        };
        assert!(s.export_plan(config).is_err());
        assert!(s.export_plan(config.av2_annex_b(track)).is_err());
        let range = ExportRange {
            end_frame: 5,
            ..config
        };
        for request in [range.into(), range.av2_annex_b(track)] {
            assert_eq!(
                s.export_plan(request).unwrap().first_picture,
                Some(FrameId(5))
            );
        }
        assert_eq!(
            export_sample_bytes(&s, range.av2_annex_b(track)).unwrap(),
            &IVF[44..286]
        );
        let reopened =
            Inputs::from_bytes("clip.mp4", export_sample_bytes(&s, range).unwrap(), None).unwrap();
        assert_eq!(reopened.presentation().pictures().len(), 1);
    }
}

#[test]
fn closed_keys_retain_in_band_operating_point_sources_even_with_identical_nclx() {
    let key = &IVF[46..286];
    let first = [FULL_709, key].concat();
    for nclx in [false, true] {
        let s = single_video_file(entry(Au02, nclx), &[&first, key, key]);
        let keys: Vec<_> = s
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::VideoKey)
            .collect();
        assert_eq!(keys.len(), 3);
        let track = s.tracks[0].id;
        for other in &keys[1..] {
            let exact = ExportRange {
                start_frame: other.index,
                end_frame: other.index,
                snap_to_gop_idr: false,
            };
            for request in [exact.into(), exact.av2_annex_b(track)] {
                let reason = s.export_plan(request).unwrap_err().to_string();
                assert!(reason.contains(&format!("#{}", keys[0].index)), "{reason}");
                let aligned = analyzer_inputs::ExportRequest {
                    range: ExportRange {
                        snap_to_gop_idr: true,
                        ..exact
                    },
                    ..request
                };
                assert_eq!(
                    s.export_plan(aligned).unwrap().first_picture,
                    Some(keys[0].id)
                );
                let clip = export_sample_bytes(&s, aligned).unwrap();
                assert!(clip.windows(FULL_709.len()).any(|b| b == FULL_709));
            }
        }
    }
}

#[test]
fn annex_b_extracts_all_layers_without_requiring_a_single_transport_configuration() {
    use analyzer_inputs::MovieInventory;
    for (kind, raw, spans, sync) in [
        (Au02, CLOSED, &[0, 89, 112, 203, 234, 260][..], &[1, 3][..]),
        (Au02, TIP, &[0, 86, 113, 130], &[1]),
        (Av02, TIP, &[0, 86, 113, 130], &[1]),
    ] {
        let mut entry = match kind {
            Au02 => layered_entry(None, false, None),
            Av02 => layered_entry(
                Some([&[0, 2][..], &TIP[2..42]].concat()),
                true,
                Some((2, false)),
            ),
        };
        if raw == TIP
            && let SampleEntry::Av2 { visual, .. } = &mut entry
        {
            *visual = VisualSampleEntryHeader::new(64, 64);
        }
        // Sample payloads omit TD. av02 also keeps the first SH out of band.
        let samples: Vec<_> = spans
            .windows(2)
            .map(|w| {
                let start = if w[0] == 0 && kind == Av02 {
                    42
                } else {
                    w[0] + 2
                };
                &raw[start..w[1]]
            })
            .collect();
        let s = layered_file(entry, &samples, sync);
        let track = s.mp4_av2_tracks().next().unwrap().id;
        let full = ExportRange {
            start_frame: 0,
            end_frame: s.frames.len() - 1,
            snap_to_gop_idr: true,
        };
        let request = full.av2_annex_b(track);
        let plan = s.export_plan(request).unwrap();
        assert_eq!(plan.config_count, 1);
        assert_eq!(plan.total_bytes, raw.len());
        assert_eq!(export_sample_bytes(&s, request).unwrap(), raw);
        assert_eq!(annex_b(&remux_layers(&s, full)), raw);
        let prefix = ExportRange {
            end_frame: s.frame(sample_ids(&s)[1]).unwrap().index,
            ..full
        };
        assert_eq!(annex_b(&remux_layers(&s, prefix)), &raw[..spans[2]]);
        let last = ExportRange {
            start_frame: full.end_frame,
            snap_to_gop_idr: false,
            ..full
        };
        assert!(s.export_plan(last.av2_annex_b(track)).is_err());
        assert!(s.export_plan(last).is_err());
        let snapped = ExportRange {
            snap_to_gop_idr: true,
            ..last
        };
        let start = spans[*sync.last().unwrap() as usize - 1];
        assert_eq!(annex_b(&remux_layers(&s, snapped)), &raw[start..]);
        assert_eq!(
            export_sample_bytes(&s, snapped.av2_annex_b(track)).unwrap(),
            &raw[start..]
        );
    }
}

const CLOSED: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-x-closed.obu");
const RESTART: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-x-restart.obu");
const RENUMBER: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-x-renumber.obu");
const SEF: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-x-sef.obu");
const TIP: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");

fn layered_entry(record: Option<Vec<u8>>, pixels: bool, color: Option<(u16, bool)>) -> SampleEntry {
    let mut entry = match record {
        Some(record) => av2_entry(Av02, record),
        None => av2_entry(Au02, vec![7, 255]),
    };
    let SampleEntry::Av2 {
        visual,
        visual_ext,
        pixi,
        ..
    } = &mut entry
    else {
        unreachable!()
    };
    *visual = VisualSampleEntryHeader::new(128, 96);
    *pixi = pixels.then(|| {
        mp4_formats::boxes::Av2PixelInformationBox::decode_exact(Bytes::from_static(&[
            0, 0, 0, 1, 3, 8, 8, 8, 0x40, 0x60, 0x80,
        ]))
        .unwrap()
    });
    visual_ext.colr = color.map(|(v, full_range_flag)| ColourInformationBox {
        colour_type: ColourType::Nclx {
            colour_primaries: v,
            transfer_characteristics: v,
            matrix_coefficients: v,
            full_range_flag,
        },
    });
    entry
}

fn layered_file(
    entry: SampleEntry,
    samples: &[&[u8]],
    sync: &[u32],
) -> analyzer_inputs::AnalysisSession {
    layered_file_with(entry, samples, sync, |_| {})
}

fn layered_file_with(
    entry: SampleEntry,
    samples: &[&[u8]],
    sync: &[u32],
    edit: impl FnOnce(&mut SampleTableBox),
) -> analyzer_inputs::AnalysisSession {
    Inputs::from_bytes(
        "layers.mp4",
        layered_bytes(entry, samples, sync, edit),
        None,
    )
    .unwrap()
}

pub(super) fn layered_bytes(
    entry: SampleEntry,
    samples: &[&[u8]],
    sync: &[u32],
    edit: impl FnOnce(&mut SampleTableBox),
) -> Bytes {
    let mut bytes = video_bytes(entry, samples, |stbl| {
        stbl.stss = Some(mp4_formats::boxes::SyncSampleBox {
            full_header: FullBoxHeader::new(0, 0),
            sample_numbers: sync
                .iter()
                .copied()
                .map(|i| NonZeroU32::new(i).unwrap())
                .collect(),
        });
        edit(stbl);
    })
    .to_vec();
    bytes[16..20].copy_from_slice(b"av02");
    Bytes::from(bytes)
}

pub(super) fn complete_av2(
    bytes: Bytes,
) -> analyzer_inputs::AnalyzerResult<analyzer_inputs::AnalysisSession> {
    use analyzer_inputs::{ByteSource, InputOptions, formats};
    InputOptions::default()
        .with_av2_complete_stream()
        .open_source(ByteSource::from_bytes("complete.mp4", bytes), formats::MP4)
}

#[test]
fn complete_av2_files_release_only_the_remaining_outputs_at_the_final_instruction() {
    use analyzer_inputs::{ingest::elementary::assemblies, presentation::DisplayRelease};

    for (entry, samples, shown, tail) in [
        (
            entry(Av02, false),
            vec![&IVF[68..286], &IVF[300..530]],
            vec![0],
            1,
        ),
        (
            entry(Au02, false),
            vec![&IVF[46..286], &IVF[300..530]],
            vec![0],
            1,
        ),
        (
            layered_entry(None, false, None),
            vec![&RESTART[2..291], &RESTART[293..523], &RESTART[525..544]],
            vec![0, 1, 3],
            2,
        ),
    ] {
        let bytes = layered_bytes(entry, &samples, &[1], |_| {});
        let cut = Inputs::from_bytes("complete.mp4", bytes.clone(), None).unwrap();
        let whole = complete_av2(bytes).unwrap();
        assert_eq!(cut.frames.len(), whole.frames.len());
        assert_eq!(cut.sub_units.len(), whole.sub_units.len());
        assert!(!assemblies(&cut).unwrap().av2_complete_stream());
        assert!(assemblies(&whole).unwrap().av2_complete_stream());
        let old = cut.presentation();
        let graph = whole.presentation();
        assert_eq!(old.actions().len(), graph.actions().len());
        for (before, after) in old.actions().iter().zip(graph.actions()) {
            // A picture released at its own instruction acquires a display ID.
            let mut expected = before.clone();
            if before.id == graph.pictures()[tail as usize].producer
                && before.id == graph.displays().last().unwrap().trigger
            {
                assert!(before.display.is_none());
                expected.display = Some(graph.displays().last().unwrap().id);
            }
            assert_eq!(after, &expected);
        }
        assert!(old.pictures().iter().eq(graph.pictures().iter()));
        assert!(old.displays().iter().map(|d| d.target.unwrap().0).eq(shown));
        assert!(
            old.displays()
                .iter()
                .eq(graph.displays().iter().take(old.displays().len()))
        );
        assert_eq!(graph.displays().len(), old.displays().len() + 1);
        let event = graph.displays().last().unwrap();
        assert_eq!(event.release, DisplayRelease::EndOfBitstream);
        assert_eq!(event.target.unwrap().0, tail);
        assert_eq!(
            graph.action(event.trigger).unwrap().record,
            *sample_ids(&whole).last().unwrap()
        );
        let producer = sample_ids(&whole)[1];
        assert_eq!(whole.display_clock_record(event.id), Some(producer));
        assert_eq!(whole.display_time(event.id), whole.frame_time(producer));
        assert_eq!(whole.frame(producer).unwrap().pts_ms, 40);
        assert_eq!(annex_b(&cut), annex_b(&whole));
    }
}

#[test]
fn complete_av2_drains_each_track_at_its_own_last_sample() {
    use analyzer_inputs::presentation::DisplayRelease;
    let mut movie = super::av2_alpha::alpha_movie(9, 4);
    let mut media = Vec::new();
    for (i, track) in movie.tracks.iter_mut().enumerate() {
        let kind = if i == 0 { Av02 } else { Au02 };
        let key = if i == 0 { &IVF[68..286] } else { &IVF[46..286] };
        let delta = &IVF[300..530];
        track.tref = None;
        track.mdia.hdlr.handler_type = HandlerType::Video;
        track.mdia.minf.stbl = single_stbl(
            entry(kind, false),
            vec![key.len() as u32, delta.len() as u32],
            40,
            0,
        );
        track.mdia.minf.stbl.stss = Some(mp4_formats::boxes::SyncSampleBox {
            full_header: FullBoxHeader::new(0, 0),
            sample_numbers: vec![NonZeroU32::new(1).unwrap()],
        });
        media.push([key, delta].concat());
    }
    let bytes = super::av2_alpha::file_with_samples(&movie, &[&media[0], &media[1]]);
    let whole = complete_av2(bytes).unwrap();
    let graph = whole.presentation();
    assert_eq!(graph.displays().len(), 4);
    for track in &whole.tracks {
        let expected = whole
            .frames
            .iter()
            .rev()
            .find(|f| f.track_id == track.id && f.kind != FrameKind::Config)
            .unwrap()
            .id;
        let last = graph
            .displays()
            .iter()
            .filter(|d| {
                d.release == DisplayRelease::EndOfBitstream
                    && graph.action(d.trigger).unwrap().track == track.id
            })
            .collect::<Vec<_>>();
        assert_eq!(last.len(), 1);
        assert_eq!(graph.action(last[0].trigger).unwrap().record, expected);
        assert_eq!(whole.display_clock_record(last[0].id), Some(expected));
    }
}

#[test]
fn complete_av2_ignores_unused_descriptions_and_empty_alternate_tracks() {
    use super::av2_alpha::{alpha_movie, file_with_samples};
    let mut movie = alpha_movie(9, 4);
    let idr = len_prefixed_idr();
    let key = &IVF[46..286];
    movie.tracks[0].mdia.minf.stbl = single_stbl(entry(Au02, false), vec![key.len() as u32], 40, 0);
    let other = &mut movie.tracks[1];
    other.mdia.hdlr.handler_type = HandlerType::Video;
    other.tref = None;
    other.mdia.minf.stbl = single_stbl(avc_entry(), vec![idr.len() as u32], 40, 0);
    other.mdia.minf.stbl.stsd.entries.push(entry(Av02, false));
    let mixed = complete_av2(file_with_samples(&movie, &[key, &idr])).unwrap();
    assert_eq!(mixed.tracks.len(), 2);
    // An AVC sample has a container frame and sub-units. Only the AV2
    // assembler contributes to this presentation graph.
    let samples: Vec<_> = mixed
        .frames
        .iter()
        .filter(|f| f.kind != FrameKind::Config)
        .collect();
    assert_eq!(samples.len(), 2);
    assert!(
        samples
            .iter()
            .all(|s| s.kind == FrameKind::VideoKey && !s.sub_units.is_empty())
    );
    assert!(
        samples
            .iter()
            .any(|s| s.codec == analyzer_inputs::codecs::AVC)
    );
    assert_eq!(mixed.presentation().pictures().len(), 1);
    let display = mixed.presentation().displays().first().unwrap();
    assert_eq!(
        mixed
            .frame(mixed.display_clock_record(display.id).unwrap())
            .unwrap()
            .codec,
        analyzer_inputs::codecs::AV2
    );

    let empty = &mut movie.tracks[1];
    empty.tkhd.duration = 0;
    empty.mdia.mdhd.duration = 0;
    empty.mdia.minf.stbl = single_stbl(entry(Av02, false), Vec::new(), 40, 0);
    empty.mdia.minf.stbl.stco.offsets.clear();
    let spare = complete_av2(file_with_samples(&movie, &[key, &[]])).unwrap();
    assert_eq!(spare.tracks.len(), 2);
    assert_eq!(spare.presentation().pictures().len(), 1);
}

#[test]
fn complete_av2_does_not_recover_past_bad_samples_or_an_undeclared_stream() {
    let key = &IVF[46..286];
    let delta = &IVF[300..530];
    let good = layered_bytes(entry(Au02, false), &[key], &[1], |_| {});
    let whole = complete_av2(good).unwrap();
    let only_avc = video_bytes(avc_entry(), &[&len_prefixed_idr()], |_| {});
    assert!(matches!(
        complete_av2(only_avc),
        Err(analyzer_inputs::AnalyzerError::UnsupportedFormat(_))
    ));
    assert!(
        analyzer_inputs::ingest::elementary::assemblies(&whole)
            .unwrap()
            .av2_complete_stream()
    );
    assert_eq!(whole.presentation().displays().len(), 1);
    for (samples, sync) in [
        (vec![delta], vec![]),
        (vec![key, &delta[..delta.len() - 1], key], vec![1, 3]),
        (vec![&CLOSED[11..49], &CLOSED[11..89]], vec![1, 2]),
    ] {
        let bytes = layered_bytes(layered_entry(None, false, None), &samples, &sync, |_| {});
        assert!(Inputs::from_bytes("cut.mp4", bytes.clone(), None).is_ok());
        assert!(complete_av2(bytes).is_err());
    }
}

pub(super) fn sample_ids(s: &analyzer_inputs::AnalysisSession) -> Vec<FrameId> {
    s.frames
        .iter()
        .filter(|f| f.kind != FrameKind::Config)
        .map(|f| f.id)
        .collect()
}

fn remux_layers(
    s: &analyzer_inputs::AnalysisSession,
    range: ExportRange,
) -> analyzer_inputs::AnalysisSession {
    use analyzer_inputs::MovieInventory;
    let plan = s.export_plan(range).unwrap();
    let first = plan.first_picture.unwrap();
    let output = export_sample_bytes(s, range).unwrap();
    let clip = Inputs::from_bytes("layered-clip.mp4", output, None).unwrap();
    let ids = sample_ids(s);
    let start = ids.iter().position(|&id| id == first).unwrap();
    let end = ids.partition_point(|&id| s.frame(id).unwrap().index <= plan.output.end_frame);
    let expected = &ids[start..end];
    let base = s.mp4_record(first).unwrap().dts_ns;
    let result = sample_ids(&clip);
    assert_eq!(expected.len(), result.len(), "{:?}", clip.diagnostics);
    for (&old, new) in expected.iter().zip(result) {
        let before = s.mp4_record(old).unwrap();
        let after = clip.mp4_record(new).unwrap();
        assert_eq!(before.dts_ns - base, after.dts_ns);
        assert_eq!(before.pts_ns - base, after.pts_ns);
        assert_eq!(before.av2_direct_layer, after.av2_direct_layer);
        let source = s.mp4_description(old).unwrap();
        let copied = clip.mp4_description(new).unwrap();
        assert_eq!(
            s.source.slice(source.range.clone()).unwrap(),
            clip.source.slice(copied.range.clone()).unwrap(),
        );
        assert_eq!(
            s.source
                .slice(s.frame(old).unwrap().payload_range.clone())
                .unwrap(),
            clip.source
                .slice(clip.frame(new).unwrap().payload_range.clone())
                .unwrap(),
        );
    }
    clip
}

fn remux_all_layers(s: &analyzer_inputs::AnalysisSession) -> analyzer_inputs::AnalysisSession {
    remux_layers(
        s,
        ExportRange {
            start_frame: 0,
            end_frame: s.frames.len() - 1,
            snap_to_gop_idr: true,
        },
    )
}

fn annex_b(s: &analyzer_inputs::AnalysisSession) -> Vec<u8> {
    let range = ExportRange {
        start_frame: 0,
        end_frame: s.frames.len() - 1,
        snap_to_gop_idr: true,
    };
    export_sample_bytes(s, range.av2_annex_b(s.tracks[0].id))
        .unwrap()
        .to_vec()
}

#[test]
fn sap_identifiers_must_resolve_even_on_unassigned_samples() {
    use super::av2_groups::{description, sap_map};

    // X0 and X1 restart together. Only X1 contributes to the next sample.
    for (parameter, bad) in [
        (0x0001, &[1][..]), // X0 M0
        (0x1001, &[]),      // X1 M0
        (0x1f001, &[]),     // all X, M0
        (0x1fff1, &[]),     // all X, all M
        (0x1ff1, &[]),      // X1, all M
        (0x1f011, &[0, 1]), // all X, M1
        (0x0081, &[0, 1]),  // M8 is not a valid AV2 layer
        (0x0003, &[]),      // method reserved by the file format
    ] {
        let s = layered_file_with(
            layered_entry(None, false, None),
            &[&RESTART[2..291], &RESTART[525..544]],
            &[1],
            |table| {
                table.sgpd.push(description(FourCC::SAP, 0));
                table.sbgp.push(sap_map(parameter, &[(1, 1), (1, 0)]));
            },
        );
        let ids = sample_ids(&s);
        assert_eq!(ids.len(), 2);
        for (i, &id) in ids.iter().enumerate() {
            assert_eq!(
                s.diagnostics
                    .iter()
                    .any(|d| d.code == "MP4_AV2_SAP" && d.frame_id == Some(id)),
                bad.contains(&i),
                "{parameter:x} {:?}",
                s.diagnostics
            );
            assert_eq!(
                s.mp4_record(id).unwrap().status == Mp4DescriptionStatus::Invalid,
                bad.contains(&i)
            );
            assert!(!s.frame(id).unwrap().is_corrupted);
        }
        assert_eq!(s.presentation().pictures().len(), 3);
        if !bad.is_empty() {
            let range = ExportRange {
                start_frame: 0,
                end_frame: s.frames.len() - 1,
                snap_to_gop_idr: true,
            };
            assert!(s.export_plan(range).is_err());
            assert!(s.export_plan(range.av2_annex_b(s.tracks[0].id)).is_err());
        }
    }
}

#[test]
fn sap_flattening_cannot_extend_a_fragment_target_to_a_missing_layer() {
    use super::av2_fragments::{append_fragment, fragment};
    use super::av2_groups::{description, init_with_table, sap_map};
    let entry = layered_entry(None, false, None);
    for (parameter, valid) in [(1, false), (0x1001, true), (0x1f001, true), (0x1fff1, true)] {
        let mut bytes = init_with_table(single_stbl(entry.clone(), Vec::new(), 40, 0));
        bytes[16..20].copy_from_slice(b"av02");
        let key = [(&RESTART[2..291], 40)];
        let mut first = fragment(1, 1, None, &key);
        let traf = &mut first.trafs[0];
        traf.sgpd.push(description(FourCC::SAP, 0));
        traf.sbgp.push(sap_map(parameter, &[(1, 0x10001)]));
        append_fragment(&mut bytes, first, &key);
        let sparse = [(&RESTART[525..544], 40)];
        let mut second = fragment(2, 1, None, &sparse);
        second.trafs[0].truns[0].samples[0].flags = Some(SampleFlags::non_sync());
        append_fragment(&mut bytes, second, &sparse);
        let s = Inputs::from_bytes("sap.mp4", bytes.into(), None).unwrap();
        assert_eq!(sample_ids(&s).len(), 2, "{:?}", s.diagnostics);
        assert!(
            !s.diagnostics.iter().any(|d| d.code == "MP4_AV2_SAP"),
            "{:?}",
            s.diagnostics
        );
        let all = ExportRange {
            start_frame: 0,
            end_frame: s.frames.len() - 1,
            snap_to_gop_idr: true,
        };
        assert!(s.export_plan(all.av2_annex_b(s.tracks[0].id)).is_ok());
        if valid {
            assert_eq!(
                super::av2_groups::clip_table(&s, all).sbgp,
                [sap_map(parameter, &[(1, 1), (1, 0)])]
            );
        } else {
            for error in [
                s.export_plan(all).unwrap_err(),
                export_sample_bytes(&s, all).unwrap_err(),
            ] {
                let analyzer_inputs::AnalyzerError::Container(context) = error else {
                    panic!("expected an invalid SAP table, got {error:?}");
                };
                assert_eq!(
                    context.context().reason().unwrap().code(),
                    "mp4.invalid_sample_table"
                );
            }
            let key_only = ExportRange {
                end_frame: sample_ids(&s)[0].0 as usize,
                ..all
            };
            assert_eq!(
                super::av2_groups::clip_table(&s, key_only).sbgp,
                [sap_map(parameter, &[(1, 1)])]
            );
        }
    }
}

#[test]
fn sap_mapping_damage_is_visible_even_when_the_sample_cannot_be_assembled() {
    use super::av2_groups::{description, sap_map};

    // The first two samples have the same malformed AV2 payload. An absent
    // layer cannot be inferred from it, but an impossible index can be proved.
    let s = layered_file_with(
        layered_entry(None, false, None),
        &[&[0xff], &[0xff], &RESTART[2..291]],
        &[1, 3],
        |table| {
            table.sgpd.push(description(FourCC::SAP, 0));
            table.sbgp.push(sap_map(0x1001, &[(1, 2), (2, 1)]));
        },
    );
    let ids = sample_ids(&s);
    assert_eq!(ids.len(), 3);
    assert!(s.frame(ids[0]).unwrap().is_corrupted);
    assert!(s.frame(ids[1]).unwrap().is_corrupted);
    assert_eq!(s.frame(ids[2]).unwrap().kind, FrameKind::VideoKey);
    let issues = s
        .diagnostics
        .iter()
        .filter(|d| d.code == "MP4_AV2_SAP")
        .map(|d| d.frame_id)
        .collect::<Vec<_>>();
    assert_eq!(issues, [Some(ids[0])]);
}

#[test]
fn sap_operating_point_checks_use_the_active_set_even_without_colour_or_inline_copies() {
    use super::av2_groups::{description, sap_map};
    // The first unit includes one OPS (X0, ID 0, one point). Subsequent
    // samples inherit it. av02 binds the same set via configuration OBUs.
    for external in [true, false] {
        let config = external.then(|| [&[0, 2][..], &TIP[2..42]].concat());
        let first = if external { &TIP[42..86] } else { &TIP[2..86] };
        let mut entry = layered_entry(config, external, external.then_some((2, false)));
        if let SampleEntry::Av2 { visual, .. } = &mut entry {
            *visual = VisualSampleEntryHeader::new(64, 64);
        }
        for (param, invalid) in [
            (0x02, false),
            (0x72, false),
            (0x12, true),
            (0x82, true),
            (0xf802, true),
        ] {
            let s = layered_file_with(
                entry.clone(),
                &[first, &TIP[88..113], &TIP[115..]],
                &[1],
                |table| {
                    table.sgpd.push(description(FourCC::SAP, 0));
                    table.sbgp.push(sap_map(param, &[(1, 1), (2, 0)]));
                },
            );
            let ids = sample_ids(&s);
            assert_eq!(ids.len(), 3);
            for id in ids {
                assert_eq!(
                    s.diagnostics
                        .iter()
                        .any(|d| d.code == "MP4_AV2_SAP" && d.frame_id == Some(id)),
                    invalid,
                    "{param:x} {:?}",
                    s.diagnostics
                );
                assert_eq!(
                    s.mp4_record(id).unwrap().status == Mp4DescriptionStatus::Invalid,
                    invalid
                );
            }
            if !invalid {
                assert_eq!(annex_b(&s), TIP);
                let output = super::av2_groups::clip_table(
                    &s,
                    ExportRange {
                        start_frame: 0,
                        end_frame: s.frames.len() - 1,
                        snap_to_gop_idr: true,
                    },
                );
                assert_eq!(output.sbgp, [sap_map(param, &[(1, 1), (2, 0)])]);
                assert_eq!(output.sgpd[0].entries[0].payload[0], 1);
                assert_eq!(annex_b(&remux_all_layers(&s)), TIP);
            }
        }
    }
}

#[test]
fn sparse_extended_layers_retain_their_references_across_a_partial_restart() {
    use analyzer_inputs::ingest::elementary::assemblies;
    for (raw, spans, count) in [
        (RESTART, &[0, 291, 523, 544, 795, 1045, 1066][..], 8),
        (RENUMBER, &[0, 291, 523, 544, 797, 1048, 1070], 8),
        (SEF, &[0, 87, 110, 160, 166, 186], 7),
    ] {
        let samples: Vec<_> = spans.windows(2).map(|w| &raw[w[0] + 2..w[1]]).collect();
        let s = layered_file(layered_entry(None, false, None), &samples, &[1]);
        assert_eq!(
            assemblies(&s).unwrap().frames().len(),
            count,
            "{:?}",
            s.diagnostics
        );
        let ids = sample_ids(&s);
        assert_eq!(ids.len(), samples.len());
        let declaration = s.mp4_av2_declaration(ids[0]).unwrap();
        for id in ids {
            assert_eq!(s.mp4_av2_declaration(id), Some(declaration));
            assert!(s.mp4_config(id).is_none());
            assert_eq!(
                s.mp4_record(id).unwrap().status,
                Mp4DescriptionStatus::Supported
            );
        }
        assert_eq!(annex_b(&s), raw);
        assert_eq!(annex_b(&remux_all_layers(&s)), raw);
    }
}

#[test]
fn the_first_msdo_preserves_sparse_decoder_and_property_identities() {
    for (old, new, depth) in [(123, 163, false), (163, 123, false), (123, 163, true)] {
        let first = &CLOSED[old..old + 40];
        let second = [&CLOSED[114..123], &CLOSED[new..new + 40]].concat();
        let last = &CLOSED[205..234];
        let s = layered_file(
            if depth {
                direct_pixels(&[0, 0, 0, 1, 1, 8, 0xc0], None)
            } else {
                layered_entry(None, false, None)
            },
            &[first, &second, last],
            &[1],
        );
        let ids = sample_ids(&s);
        assert_eq!(ids.len(), 3);
        assert_eq!(s.presentation().displays().len(), 4, "{:?}", s.diagnostics);
        let clip = remux_all_layers(&s);
        if depth {
            assert_eq!(
                ids.iter()
                    .map(|&id| s.mp4_record(id).unwrap().av2_direct_layer)
                    .collect::<Vec<_>>(),
                [Some((1, 0)), None, Some((1, 0))]
            );
            // A raw OBU stream cannot preserve the container's depth role.
            let graph = clip.presentation();
            assert_eq!(
                graph
                    .displays()
                    .iter()
                    .map(|d| graph.auxiliary_plane(d.id))
                    .collect::<Vec<_>>(),
                [
                    Some(AuxiliaryPlane::Depth),
                    None,
                    Some(AuxiliaryPlane::Depth),
                    None
                ]
            );
            continue;
        }
        let expected = [
            &CLOSED[..2],
            first,
            &CLOSED[112..114],
            &second,
            &CLOSED[203..234],
        ]
        .concat();
        assert_eq!(annex_b(&s), expected);
        assert_eq!(annex_b(&remux_all_layers(&s)), expected);
    }
}

#[test]
fn the_first_msdo_cannot_turn_an_old_physical_label_into_a_different_property_target() {
    let mut second = CLOSED[114..123].to_vec();
    second[6] = 0x40; // X1 became stream 0, the new, lower X0 became stream 1.
    second.extend_from_slice(&CLOSED[11..49]);
    for (old_x, samples) in [
        (1, [&CLOSED[123..163], second.as_slice(), &CLOSED[91..101]]),
        // X0 is not listed in [X1, X2]; it does not become logical stream 0.
        (0, [&CLOSED[11..49], &CLOSED[114..163], &CLOSED[205..223]]),
    ] {
        let entry = direct_pixels(&[0, 0, 0, 1, 1, 8, 0xc0], None);
        let s = layered_file(entry, &samples, &[1]);
        let ids = sample_ids(&s);
        assert_eq!(s.presentation().displays().len(), 3, "{:?}", s.diagnostics);
        assert_eq!(
            ids.iter()
                .map(|&id| s.mp4_record(id).unwrap().av2_direct_layer)
                .collect::<Vec<_>>(),
            [Some((old_x, 0)), None, None],
            "{:?}",
            s.diagnostics
        );
        for (&id, shown) in ids[1..]
            .iter()
            .zip(s.presentation().displays().iter().skip(1))
        {
            assert_eq!(s.presentation().auxiliary_plane(shown.id), None);
            assert!(
                s.diagnostics
                    .iter()
                    .any(|d| d.frame_id == Some(id) && d.code == "MP4_AV2_INVALID")
            );
        }
    }
}

#[test]
fn the_first_msdo_cannot_redirect_a_later_visual_group_after_an_ungrouped_sample() {
    use super::av2_groups::{description, runs};
    let mut second = CLOSED[114..123].to_vec();
    second[6] = 0x40; // X1 moves to stream 0, new X0 is stream 1.
    second.extend_from_slice(&CLOSED[11..49]);
    let samples = [&CLOSED[123..163], second.as_slice(), &CLOSED[91..101]];
    for kind in [FourCC::PASR, FourCC::CASG] {
        for first in [0, 1] {
            let s = layered_file_with(layered_entry(None, false, None), &samples, &[1], |table| {
                table.sgpd.push(description(kind, 0));
                table.sbgp.push(runs(kind, &[(1, first), (1, 0), (1, 1)]));
            });
            let ids = sample_ids(&s);
            assert_eq!(s.presentation().displays().len(), 3, "{:?}", s.diagnostics);
            assert_eq!(s.mp4_record(ids[0]).unwrap().av2_direct_layer, Some((1, 0)));
            assert_eq!(s.mp4_record(ids[2]).unwrap().av2_direct_layer, None);
            let invalid: Vec<_> = s
                .diagnostics
                .iter()
                .filter(|d| d.code == "MP4_AV2_INVALID")
                .map(|d| d.frame_id)
                .collect();
            assert_eq!(invalid, [Some(ids[2])], "{:?}", s.diagnostics);
            assert!(
                s.export_plan(ExportRange {
                    start_frame: 0,
                    end_frame: s.frames.len() - 1,
                    snap_to_gop_idr: true,
                })
                .is_err()
            );
        }
    }
}

#[test]
fn complete_av2_preserves_the_file_timeline_when_transport_properties_conflict() {
    let first = [FULL_709, &IVF[46..286]].concat();
    let mut pixels = layered_entry(None, true, Some((1, true)));
    let SampleEntry::Av2 { pixi, .. } = &mut pixels else {
        unreachable!()
    };
    *pixi = Some(
        mp4_formats::boxes::Av2PixelInformationBox::decode_exact(
            &[0, 0, 0, 1, 3, 10, 10, 10, 0x40, 0x60, 0x80][..],
        )
        .unwrap(),
    );

    for (entry, issue) in [
        (
            layered_entry(None, false, Some((6, false))),
            "MP4_AV2_INVALID",
        ),
        (pixels, "MP4_AV2_PIXI"),
    ] {
        let bytes = layered_bytes(entry, &[&first, &IVF[300..530]], &[1], |_| {});
        let s = complete_av2(bytes).unwrap();
        let ids = sample_ids(&s);
        assert_eq!(ids.len(), 2);
        assert!(
            s.diagnostics
                .iter()
                .any(|d| d.code == issue && d.frame_id == Some(ids[0])),
            "{:?}",
            s.diagnostics
        );
        assert_eq!(
            s.mp4_record(ids[0]).unwrap().status,
            Mp4DescriptionStatus::Invalid
        );
        assert!(!s.frame(ids[0]).unwrap().is_corrupted);
        assert_eq!(s.presentation().pictures().len(), 2);
        assert_eq!(s.presentation().displays().len(), 2);
        let range = ExportRange {
            start_frame: 0,
            end_frame: s.frames.len() - 1,
            snap_to_gop_idr: true,
        };
        assert!(s.export_plan(range).is_err());
        assert!(s.export_plan(range.av2_annex_b(s.tracks[0].id)).is_err());
    }
}

#[test]
fn complete_av2_distinguishes_a_missing_property_target_from_a_missing_picture() {
    let first = [&RESTART[2..11], &RESTART[251..291]].concat();
    let bytes = layered_bytes(
        layered_entry(None, true, Some((1, true))),
        &[&first, &RESTART[525..544]],
        &[1],
        |_| {},
    );
    let whole = complete_av2(bytes).unwrap();
    let ids = sample_ids(&whole);
    assert_eq!(ids.len(), 2);
    assert_eq!(whole.mp4_record(ids[0]).unwrap().av2_direct_layer, None);
    assert_eq!(whole.presentation().displays().len(), 2);
    assert!(
        whole
            .diagnostics
            .iter()
            .any(|d| d.code == "MP4_AV2_INVALID" && d.frame_id == Some(ids[0]))
    );
}

fn direct_pixels(payload: &[u8], color: Option<(u16, bool)>) -> SampleEntry {
    let mut entry = layered_entry(None, false, color);
    let SampleEntry::Av2 { pixi, .. } = &mut entry else {
        unreachable!()
    };
    *pixi = Some(mp4_formats::boxes::Av2PixelInformationBox::decode_exact(payload).unwrap());
    entry
}

fn allows_colour_preview(
    s: &analyzer_inputs::AnalysisSession,
    event: analyzer_inputs::presentation::DisplayEventId,
) -> bool {
    use analyzer_inputs::ingest::{av2_allows_colour_preview, elementary::assemblies};
    let instruction = s.presentation().display_instruction(event).unwrap();
    av2_allows_colour_preview(s, assemblies(s).unwrap().for_action(instruction).unwrap())
}

#[test]
fn direct_depth_follows_the_selected_stream_through_renumbering_and_sparse_redisplay() {
    let entry = direct_pixels(&[0, 0, 0, 1, 1, 8, 0xc0], None);
    // Omit the X0 delta in the middle sample. Its only instruction is
    // X1, which becomes the direct layer only after the next MSDO.
    let samples = [&CLOSED[2..89], &CLOSED[101..112], &CLOSED[114..203]];
    let s = layered_file(entry.clone(), &samples, &[1, 3]);
    let ids = sample_ids(&s);
    let graph = s.presentation();
    assert_eq!(graph.displays().len(), 5, "{:?}", s.diagnostics);
    let direct: Vec<_> = ids
        .iter()
        .map(|&id| s.mp4_record(id).unwrap().av2_direct_layer)
        .collect();
    assert_eq!(direct, [Some((0, 0)), None, Some((1, 0))]);
    for (event, is_depth) in graph
        .displays()
        .iter()
        .zip([true, false, false, true, false])
    {
        // Both the monochrome depth view and its neighbour remain inspectable.
        assert!(allows_colour_preview(&s, event.id));
        let role = is_depth.then_some(AuxiliaryPlane::Depth);
        assert_eq!(graph.auxiliary_plane(event.id), role);
        assert_eq!(graph.picture_plane(event.target.unwrap()), role);
    }
    for (id, primary) in ids.into_iter().zip([1, 2, 4]) {
        assert_eq!(
            graph.default_display(id).unwrap().id,
            graph.displays()[primary].id
        );
    }
    // X0 explicitly shows its preceding picture again, with no X1 frame
    // present. Use the original layer numbering throughout this sequence.
    let s = layered_file(entry, &[&SEF[2..87], &SEF[89..110], &SEF[162..166]], &[1]);
    let graph = s.presentation();
    assert_eq!(graph.displays().len(), 5, "{:?}", s.diagnostics);
    let shown = &graph.displays()[4];
    assert!(graph.is_explicit_redisplay(shown.id));
    assert_eq!(shown.target, graph.displays()[2].target);
    assert_eq!(graph.auxiliary_plane(shown.id), Some(AuxiliaryPlane::Depth));
    assert!(graph.default_display(sample_ids(&s)[2]).is_none());
}

#[test]
fn only_a_matching_full_resolution_channel_describes_the_direct_embedded_layer() {
    // Both M0 and M1 are monochrome. Omit CI from the AVM sample for MP4.
    let raw = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-mono-edge.obu");
    let key = [&raw[2..8], &raw[17..116]].concat();
    for (bits, position, role) in [
        (8, 5, Some(AuxiliaryPlane::Depth)),
        (8, 6, None),  // reserved FULL position
        (10, 0, None), // the active sequence is 8-bit
    ] {
        let mut entry = direct_pixels(&[0, 0, 0, 1, 1, bits, 0xc2, position], None);
        let SampleEntry::Av2 { visual, .. } = &mut entry else {
            unreachable!()
        };
        *visual = VisualSampleEntryHeader::new(52, 68);
        let s = layered_file(entry, &[&key, &raw[118..188]], &[1]);
        let graph = s.presentation();
        assert_eq!(graph.displays().len(), 4, "{:?}", s.diagnostics);
        for (i, event) in graph.displays().iter().enumerate() {
            let expected = if i % 2 == 0 { role } else { None };
            assert_eq!(graph.auxiliary_plane(event.id), expected);
            assert_eq!(graph.picture_plane(event.target.unwrap()), expected);
        }
        assert_eq!(
            s.diagnostics
                .iter()
                .any(|issue| issue.code == "MP4_AV2_PIXI"),
            bits != 8
        );
    }
}

#[test]
fn a_partial_or_multichannel_pixi_cannot_identify_an_auxiliary_plane() {
    // X0 is 4:2:0. Its direct declaration cannot identify a role for
    // that entire image or for the monochrome X1 beside it.
    for payload in [
        &[0, 0, 0, 1, 1, 8, 0xc0][..],
        &[0, 0, 0, 1, 3, 8, 8, 8, 0xc0, 0xc0, 0xc0],
        &[0, 0, 0, 1, 3, 8, 8, 8, 0x40, 0x60, 0xc0],
    ] {
        let entry = direct_pixels(payload, Some((1, true)));
        let s = layered_file(entry, &[&RESTART[2..291]], &[1]);
        let graph = s.presentation();
        assert_eq!(graph.displays().len(), 2, "{:?}", s.diagnostics);
        for event in graph.displays() {
            assert_eq!(graph.auxiliary_plane(event.id), None);
            assert_eq!(graph.picture_plane(event.target.unwrap()), None);
        }
    }
}

#[test]
fn sparse_monochrome_x1_does_not_receive_x0_pixel_properties() {
    let s = layered_file(
        layered_entry(None, true, Some((1, true))),
        &[&RESTART[2..291], &RESTART[525..544]],
        &[1],
    );
    let ids = sample_ids(&s);
    assert_eq!(
        s.mp4_record(ids[1]).unwrap().status,
        Mp4DescriptionStatus::Supported,
        "{:?}",
        s.diagnostics
    );
    assert_eq!(s.mp4_record(ids[0]).unwrap().av2_direct_layer, Some((0, 0)));
    assert_eq!(s.mp4_record(ids[1]).unwrap().av2_direct_layer, None);
    assert!(!s.diagnostics.iter().any(|d| d.code == "MP4_AV2_PIXI"));
    let wire = annex_b(&s);
    assert!(wire.ends_with(&RESTART[523..544]));
}

#[test]
fn complete_av2_keeps_pending_pictures_across_independent_single_x_sequences() {
    use analyzer_inputs::presentation::DisplayRelease;
    let (key, delta) = x1_key_and_delta();
    let x0 = (&IVF[46..286], &IVF[300..530]);
    let x1 = (key.as_slice(), delta.as_slice());
    for ((ka, pa), (kb, pb)) in [(x0, x1), (x1, x0)] {
        let bytes = layered_bytes(
            layered_entry(None, false, None),
            &[ka, pa, kb, pb, ka],
            &[1, 3, 5],
            |_| {},
        );
        let cut = Inputs::from_bytes("cut.mp4", bytes.clone(), None).unwrap();
        let whole = complete_av2(bytes).unwrap();
        let ids = sample_ids(&whole);
        let graph = whole.presentation();
        assert_eq!(ids.len(), 5);
        assert_eq!(cut.presentation().displays().len(), 4);
        assert_eq!(graph.displays().len(), 5);
        // The third key only flushes the first X. The other X waits for EOF.
        for (picture, release) in [
            (1, DisplayRelease::Instruction),
            (3, DisplayRelease::EndOfBitstream),
        ] {
            let event = graph
                .reconstruction_display(analyzer_inputs::presentation::PictureId(picture))
                .unwrap();
            assert_eq!(event.release, release);
            assert_eq!(graph.action(event.trigger).unwrap().record, ids[4]);
            let producer = ids[picture as usize];
            assert_eq!(whole.display_clock_record(event.id), Some(producer));
            assert_eq!(whole.display_time(event.id), whole.frame_time(producer));
        }
        assert_eq!(annex_b(&whole), annex_b(&cut));
    }
}

#[test]
fn av2_clip_selects_a_file_history_for_distinct_single_x_keys() {
    let (key, _) = x1_key_and_delta();
    for (a, b) in [
        (&IVF[46..286], key.as_slice()),
        (key.as_slice(), &IVF[46..286]),
    ] {
        for switched in [false, true] {
            let s = layered_file_with(
                layered_entry(None, false, None),
                &[a, a, b],
                &[1, 2, 3],
                |stbl| {
                    if switched {
                        stbl.stsd.entries.push(layered_entry(None, false, None));
                        third_in_new_description(stbl);
                    }
                },
            );
            let ids = sample_ids(&s);
            assert_eq!(ids.len(), 3);
            assert!(ids.iter().all(|&id| s.mp4_config(id).is_some()));
            let clip = remux_all_layers(&s);
            let first = s.frame(ids[2]).unwrap().index;
            // With the earlier key removed the new file binds its direct
            // properties to the first remaining X, even for one stsd slot.
            let range = ExportRange {
                start_frame: first,
                end_frame: first,
                snap_to_gop_idr: true,
            };
            assert_eq!(s.export_plan(range).unwrap().first_picture, Some(ids[2]));
            let bytes = export_sample_bytes(&s, range).unwrap();
            let tail = Inputs::from_bytes("new-origin.mp4", bytes, None).unwrap();
            let only = sample_ids(&tail);
            assert_eq!(only.len(), 1);
            let x = u8::from(b == key.as_slice());
            assert_eq!(
                tail.mp4_record(only[0]).unwrap().av2_direct_layer,
                Some((x, 0))
            );
            let td = &IVF[44..46];
            assert_eq!(annex_b(&tail), [td, b].concat());
            if !switched {
                let expected = [td, a, td, a, td, b].concat();
                assert_eq!(annex_b(&s), expected);
                assert_eq!(annex_b(&clip), expected);
            }
        }
    }
}

#[test]
fn file_activation_does_not_replace_the_physical_sample_entry() {
    for (a, b, typed_first) in [
        (&IVF[44..286], &TIP[..86], true),
        (&TIP[..86], &IVF[44..286], false),
    ] {
        let s = layered_file(
            layered_entry(None, false, None),
            &[&a[2..], &b[2..]],
            &[1, 2],
        );
        let ids = sample_ids(&s);
        assert_eq!(ids.len(), 2);
        let declaration = s.mp4_av2_declaration(ids[0]).unwrap();
        assert_eq!(s.mp4_av2_declaration(ids[1]), Some(declaration));
        assert_eq!(s.mp4_config(ids[0]).is_some(), typed_first);
        assert!(s.mp4_config(ids[1]).is_none());
        assert_eq!(annex_b(&s), [a, b].concat());
        assert_eq!(annex_b(&remux_all_layers(&s)), [a, b].concat());
    }
}

#[test]
fn a_layered_av02_sample_cannot_reactivate_cancelled_metadata_with_optional_copies() {
    const BASIC: &[u8] = &[7, 0xa0, 0x1f, 0x11, 3, 0x41, 7, 0x80];
    const CANCEL: &[u8] = &[4, 0x20, 0x28, 3, 0x80];
    let config = [&[0, 3][..], BASIC, &TIP[2..42]].concat();
    let key = [CANCEL, &TIP[42..86]].concat();
    let bad = [BASIC, &TIP[88..113]].concat();
    for (second, invalid) in [(&bad[..], true), (&TIP[88..113], false)] {
        let s = layered_file(
            layered_entry(Some(config.clone()), true, Some((2, false))),
            &[&key, second, &TIP[115..130]],
            &[1],
        );
        let ids = sample_ids(&s);
        assert_eq!(
            s.diagnostics
                .iter()
                .any(|d| d.frame_id == Some(ids[1]) && d.code == "MP4_AV2_INVALID"),
            invalid,
            "{:?}",
            s.diagnostics
        );
        if invalid {
            assert_eq!(s.frame(ids[1]).unwrap().kind, FrameKind::Unit);
            assert!(s.frame(ids[1]).unwrap().is_corrupted);
        } else {
            assert_eq!(
                annex_b(&s),
                [&TIP[..2], BASIC, &TIP[2..42], &key, &TIP[86..]].concat()
            );
        }
    }
}

#[test]
fn a_layered_direct_colour_still_has_to_agree_with_its_selected_operating_point() {
    let key = [&RESTART[2..11], FULL_709, &RESTART[11..291]].concat();
    for (color, invalid) in [((6, false), true), ((1, true), false)] {
        let s = layered_file(layered_entry(None, false, Some(color)), &[&key], &[1]);
        let id = sample_ids(&s)[0];
        assert_eq!(
            s.mp4_record(id).unwrap().status == Mp4DescriptionStatus::Invalid,
            invalid
        );
        assert_eq!(
            s.diagnostics
                .iter()
                .any(|d| d.frame_id == Some(id) && d.code == "MP4_AV2_INVALID"),
            invalid
        );
        if !invalid {
            assert!(!annex_b(&s).is_empty());
        }
    }
}

#[test]
fn switching_to_file_keeps_pending_displays_and_their_producer_clock() {
    const SCALED: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-scaled.obu");
    for extra in [&TIP[2..86], &SCALED[2..168]] {
        let s = layered_file(
            layered_entry(None, false, None),
            &[&IVF[46..286], &IVF[300..530], extra],
            &[1, 3],
        );
        let ids = sample_ids(&s);
        let graph = s.presentation();
        let displays = graph.displays();
        assert_eq!(graph.pictures().len(), 4, "{:?}", s.diagnostics);
        assert_eq!(displays.len(), 4, "{:?}", s.diagnostics);
        assert_eq!(s.display_time(displays[1].id), s.frame_time(ids[1]));
        for (display, index) in displays.iter().zip([0, 1, 2, 2]) {
            assert_eq!(s.display_time(display.id), s.frame_time(ids[index]));
        }
        assert_eq!(s.mp4_av2_declaration(ids[0]), s.mp4_av2_declaration(ids[2]));
        assert!(s.mp4_config(ids[0]).is_some());
        assert!(s.mp4_config(ids[2]).is_none());
    }
}

fn x1_key_and_delta() -> (Vec<u8>, Vec<u8>) {
    // Use X1 copies of the same independently coded K/P pair. Each
    // stream's second picture is displayed only when the next CLK arrives.
    let mut a = RENUMBER[555..797].to_vec();
    a[2] = 1;
    a[26] = 1;
    let mut b = RENUMBER[817..1048].to_vec();
    b[3] = 1;
    (a, b)
}

fn x1_auxiliary_lcr(role: Auxiliary) -> [u8; 12] {
    let aux = role.as_u8() << 4;
    [11, 0xc0, 1, 4, 0, 0x10, 1, 0x10, 0x10, aux, 0x18, 0x40]
}

fn layer_pair_samples(role: Auxiliary) -> [Vec<u8>; 4] {
    let msdo = &RESTART[2..11];
    let texture = &[9, 0x40, 4, 0, 0x10, 1, 0x10, 0, 0x18, 0x40];
    let auxiliary = &x1_auxiliary_lcr(role);
    let (mut x1, delta) = x1_key_and_delta();
    let mut x0 = IVF[46..286].to_vec();
    x0[4] |= 0x20; // seq_lcr_id = 1, implicit X0.
    x1[5] |= 0x20; // Same ID, explicit X1.
    let key = [msdo, texture, &x0, auxiliary, &x1].concat();
    let pending = [&IVF[300..530], &delta].concat();
    let colour_restart = [msdo, texture, &x0].concat();
    let mask_restart = [msdo, auxiliary, &x1].concat();
    [key, pending, colour_restart, mask_restart]
}

const SHOW_PAIR: &[u8] = &[3, 0x30, 0xc0, 0x1c, 4, 0xb0, 1, 0xc0, 0x1c];

#[test]
fn embedded_alpha_distinguishes_an_implicit_release_from_the_same_triggers_redisplay() {
    use analyzer_inputs::{MovieInventory, ingest::mp4::Mp4Av2Plane};
    let [key, pending, ..] = layer_pair_samples(Auxiliary::Alpha);
    // Each SEF releases its own pending picture (hint 2) before showing
    // slot 0 again (hint 3). AVM 1.0.0 --all-layers produces K,K,P,K,P,K.
    let s = layered_file(
        layered_entry(None, true, Some((2, false))),
        &[&key, &pending, SHOW_PAIR],
        &[1],
    );
    let ids = sample_ids(&s);
    let g = s.presentation();
    let d = g.displays();
    assert_eq!(d.len(), 6, "{:?}", s.diagnostics);
    for (colour, mask, clock) in [(0, 1, 0), (2, 4, 1), (3, 5, 2)] {
        assert_eq!(
            s.mp4_av2_plane(d[colour].id),
            Mp4Av2Plane::Colour {
                opacity: d[mask].id
            }
        );
        assert_eq!(
            s.mp4_av2_plane(d[mask].id),
            Mp4Av2Plane::Auxiliary(AuxiliaryPlane::Alpha)
        );
        for id in [d[colour].id, d[mask].id] {
            let owner = g.display_instruction(id).unwrap();
            assert_eq!(owner.record, ids[clock]);
            assert_eq!(g.instruction_display(owner.id).unwrap().id, id);
            assert_eq!(g.is_explicit_redisplay(id), clock == 2);
            assert_eq!(s.display_time(id), s.frame_time(ids[clock]));
        }
    }
    assert_eq!(d[2].trigger, d[3].trigger);
    assert_eq!(d[4].trigger, d[5].trigger);
}

#[test]
fn embedded_alpha_uses_visual_groups_on_the_composition_sample() {
    use super::av2_groups::{description, runs};
    use analyzer_inputs::ingest::mp4::Mp4Av2Plane::{Colour, MissingOrAmbiguousOpacity};
    let [key, pending, ..] = layer_pair_samples(Auxiliary::Alpha);
    let entry = layered_entry(None, true, Some((2, false)));
    let build = |blocked: Option<u32>| {
        layered_file_with(entry.clone(), &[&key, &pending, SHOW_PAIR], &[1], |table| {
            table.sgpd.push(description(FourCC::PASR, 0));
            table.sbgp.push(runs(FourCC::PASR, &[(2, 1), (1, 0)]));
            table.sgpd.push(description(FourCC::CASG, 0));
            table.sbgp.push(runs(FourCC::CASG, &[(1, 0), (2, 1)]));
            if let Some(skip) = blocked {
                table.sgpd.push(description(FourCC::ILCE, 0));
                table.sbgp.push(runs(FourCC::ILCE, &[(skip, 0), (1, 1)]));
            }
        })
    };
    let source = build(None);
    let replay = remux_all_layers(&source);
    for s in [&source, &replay] {
        let ids = sample_ids(s);
        let d = s.presentation().displays();
        assert_eq!(d.len(), 6, "{:?}", s.diagnostics);
        for (i, (colour, mask)) in [(0, 1), (2, 4), (3, 5)].into_iter().enumerate() {
            let groups = s.mp4_visual_groups(ids[i]).unwrap();
            assert_eq!(
                groups
                    .pixel_aspect_ratio
                    .map(|p| (p.entry.h_spacing, p.entry.v_spacing)),
                (i != 2).then_some((4, 3))
            );
            assert_eq!(
                groups
                    .clean_aperture
                    .map(|p| p.entry.clean_aperture_width_n),
                (i != 0).then_some(60)
            );
            assert_eq!(
                s.mp4_av2_plane(d[colour].id),
                Colour {
                    opacity: d[mask].id
                }
            );
        }
        assert!(analyzer_inputs::record_preview_compatible(
            s,
            s.frame(ids[0]).unwrap()
        ));
    }
    // One SEF triggers both the pending display and its own redisplay.
    // An unsupported group on one instruction must not hide the other.
    for (skip, blocked, allowed, opacity) in [(1, 2, 3, 5), (2, 3, 2, 4)] {
        let s = build(Some(skip));
        let d = s.presentation().displays();
        assert_eq!(d[2].trigger, d[3].trigger);
        assert_eq!(s.mp4_av2_plane(d[blocked].id), MissingOrAmbiguousOpacity);
        assert_eq!(
            s.mp4_av2_plane(d[allowed].id),
            Colour {
                opacity: d[opacity].id
            }
        );
    }
}

#[test]
fn embedded_alpha_rejects_a_late_essential_group_without_losing_the_binding() {
    use super::av2_groups::{essential_group, init_with_table};
    use analyzer_inputs::ingest::mp4::Mp4Av2Plane;
    let [key, ..] = layer_pair_samples(Auxiliary::Alpha);
    let entry = layered_entry(None, true, Some((2, false)));
    let mut wire = init_with_table(single_stbl(entry, Vec::new(), 40, 0));
    wire[16..20].copy_from_slice(b"av02");
    for seq in 1..=2 {
        let mut moof = super::av2_fragments::fragment(seq, 1, None, &[(&key, 40)]);
        if seq == 2 {
            moof.trafs[0].sgpd.push(essential_group());
        }
        let offset = encode_box(FourCC::MOOF, &moof).unwrap().len() + 8;
        moof.trafs[0].truns[0].data_offset = Some(offset as i32);
        wire.extend(encode_box(FourCC::MOOF, &moof).unwrap());
        wire.extend(encode_raw_box(FourCC::MDAT, &key).unwrap());
        let s = Inputs::from_bytes("late.mp4", Bytes::copy_from_slice(&wire), None).unwrap();
        let ids = sample_ids(&s);
        assert_eq!(ids.len(), 1, "{:?}", s.diagnostics);
        assert!(s.mp4_av2_embedded_alpha(ids[0]).is_some());
        let info = s.tracks[0].container_info.as_ref().unwrap();
        assert_eq!(info.declared_sample_count, Some(seq.into()));
        assert_eq!(
            matches!(
                info.capabilities.reason,
                Some(TrackCapabilityReason::UnsupportedEssentialGroup { .. })
            ),
            seq == 2
        );
        let d = s.presentation().displays();
        assert_eq!(
            s.mp4_av2_plane(d[0].id),
            if seq == 1 {
                Mp4Av2Plane::Colour { opacity: d[1].id }
            } else {
                Mp4Av2Plane::MissingOrAmbiguousOpacity
            }
        );
        assert_eq!(
            analyzer_inputs::record_preview_compatible(&s, s.frame(ids[0]).unwrap()),
            seq == 1
        );
    }
}

#[test]
fn embedded_alpha_cannot_use_a_group_to_align_different_rasters() {
    use super::av2_groups::description;
    use analyzer_inputs::ingest::{elementary::assemblies, mp4::Mp4Av2Plane};
    use codec_av2::obu::{Av2Obu, Av2ObuHeader, Av2ObuStream};

    // Keep the X1 alpha declaration but supply a 64x64 key instead of 128x96.
    let [mut key, ..] = layer_pair_samples(Auxiliary::Alpha);
    key.truncate(key.len() - x1_key_and_delta().0.len());
    let mut small = include_bytes!("../../../../codec/av2/tests/data/gray.obu")[2..].to_vec();
    small[4] |= 0x20; // seq_lcr_id = 1
    for obu in Av2ObuStream::decode_exact(&small[..]).unwrap().obus {
        let header = Av2ObuHeader::try_new(obu.header().obu_type, 0, Some((0, 1))).unwrap();
        let layered = Av2Obu::try_new(header, obu.payload().clone()).unwrap();
        key.extend(layered.encode_to_vec().unwrap());
    }
    for grouped in [false, true] {
        let s = layered_file_with(
            layered_entry(None, true, Some((2, false))),
            &[&key],
            &[1],
            |table| {
                if grouped {
                    table.sgpd.push(description(FourCC::PASR, 1));
                }
            },
        );
        let id = sample_ids(&s)[0];
        assert!(s.mp4_av2_embedded_alpha(id).is_some());
        assert_eq!(
            assemblies(&s)
                .unwrap()
                .for_record(id)
                .map(|f| f.display_size)
                .collect::<Vec<_>>(),
            [Some((128, 96)), Some((64, 64))]
        );
        assert_eq!(
            s.mp4_av2_plane(s.presentation().displays()[0].id),
            Mp4Av2Plane::MissingOrAmbiguousOpacity
        );
        assert!(!analyzer_inputs::record_preview_compatible(
            &s,
            s.frame(id).unwrap()
        ));
    }
}

#[test]
fn embedded_alpha_in_av02_still_honours_track_wide_group_conflicts() {
    use super::av2_groups::description;
    use analyzer_inputs::ingest::mp4::Mp4Av2Plane::{Colour, MissingOrAmbiguousOpacity};
    let lcr = &auxiliary_lcr(Auxiliary::Alpha);
    let config = [&[0, 2][..], lcr, &TIP[8..42]].concat();
    let entry = layered_entry(Some(config), true, Some((2, false)));
    for conflict in [false, true] {
        let s = layered_file_with(entry.clone(), &[&TIP[42..86]], &[1], |table| {
            table.sgpd.push(description(FourCC::PASR, 1));
            if conflict {
                // Even an unused entry with an equivalent ratio conflicts.
                let mut alternate = entry.clone();
                let SampleEntry::Av2 { pasp, .. } = &mut alternate else {
                    unreachable!()
                };
                *pasp = Some(mp4_formats::boxes::PixelAspectRatioBox {
                    h_spacing: 4,
                    v_spacing: 3,
                });
                table.stsd.entries.push(alternate);
            }
        });
        let d = s.presentation().displays();
        assert_eq!(
            s.mp4_visual_group_conflict(TrackId(0)),
            conflict.then_some(FourCC::PASR)
        );
        let expected = if conflict {
            MissingOrAmbiguousOpacity
        } else {
            Colour { opacity: d[1].id }
        };
        assert_eq!(s.mp4_av2_plane(d[0].id), expected);
    }
}

#[test]
fn av2_auxiliary_lcr_keeps_delayed_and_explicit_redisplays_attached_to_their_instructions() {
    use analyzer_inputs::ingest::mp4::Mp4Av2Plane;
    let [key, pending, ..] = layer_pair_samples(Auxiliary::Segmentation);
    let s = layered_file(
        layered_entry(None, false, None),
        &[&key, &pending, SHOW_PAIR],
        &[1],
    );
    let g = s.presentation();
    let d = g.displays();
    assert_eq!(d.len(), 6, "{:?}", s.diagnostics);
    assert_eq!(d[4].trigger, d[5].trigger);
    assert!(!g.is_explicit_redisplay(d[4].id));
    assert!(g.is_explicit_redisplay(d[5].id));
    for index in [1, 4, 5] {
        assert_eq!(
            s.mp4_av2_plane(d[index].id),
            Mp4Av2Plane::Auxiliary(AuxiliaryPlane::Segmentation)
        );
    }
}

#[test]
fn embedded_alpha_needs_matching_rasters_and_never_previews_an_unpaired_pending_picture() {
    use analyzer_inputs::{MovieInventory, ingest::mp4::Mp4Av2Plane};
    let [key, pending, _, _] = layer_pair_samples(Auxiliary::Alpha);
    let entry = layered_entry(None, true, Some((2, false)));
    let mut fields = entry.clone();
    let SampleEntry::Av2 { visual_ext, .. } = &mut fields else {
        unreachable!()
    };
    visual_ext.fiel = Some(mp4_formats::boxes::FieldHandlingBox {
        field_count: 2,
        field_ordering: 1,
    });
    let s = layered_file(fields, &[&key], &[1]);
    assert_eq!(
        s.mp4_av2_plane(s.presentation().displays()[0].id),
        Mp4Av2Plane::MissingOrAmbiguousOpacity
    );
    assert!(!analyzer_inputs::record_preview_compatible(
        &s,
        s.frame(sample_ids(&s)[0]).unwrap()
    ));

    let colour_len = IVF[300..530].len();
    for picture in [&pending[..colour_len], &pending[colour_len..]] {
        let s = layered_file(entry.clone(), &[&key, picture], &[1]);
        let id = sample_ids(&s)[1];
        let graph = s.presentation();
        assert_eq!(graph.has_display(id), Some(false));
        assert_eq!(graph.sole_reconstruction(id), None);
    }
}

#[test]
fn sparse_alpha_does_not_hide_a_pending_independent_view() {
    use analyzer_inputs::ingest::mp4::Mp4Av2Plane;
    // Extend the two-stream announcement with an independent X2.
    // Only X0 / X1 carry the texture / alpha declarations.
    let msdo = [10, 0x50, 0x24, 0x24, 0x40, 0, 2, 0x42, 0x44, 0x42, 0x70];
    let [pair, pending, _, _] = layer_pair_samples(Auxiliary::Alpha);
    let x2 = &RENUMBER[555..797];
    let key = [&msdo[..], &pair[9..], x2].concat();
    let restart = [&msdo[..], x2].concat();
    for alpha in [&[][..], &pending[IVF[300..530].len()..]] {
        let delta = [alpha, &RENUMBER[817..1048]].concat();
        let file = layered_file(
            layered_entry(None, true, Some((2, false))),
            &[&key, &delta, &restart],
            &[1],
        );
        let ids = sample_ids(&file);
        let graph = file.presentation();
        let pending = file.frame(ids[1]).unwrap();
        let view = graph
            .displays()
            .iter()
            .find(|event| {
                file.display_clock_record(event.id) == Some(ids[1])
                    && file.mp4_av2_plane(event.id) == Mp4Av2Plane::Independent
            })
            .unwrap_or_else(|| panic!("{:?} {:?}", file.diagnostics, graph.displays()));
        assert_eq!(graph.action(view.trigger).unwrap().record, ids[2]);
        assert!(file.mp4_av2_embedded_alpha(ids[1]).is_some());
        assert_eq!(
            graph.sole_reconstruction(ids[1]).is_some(),
            alpha.is_empty()
        );
        assert_eq!(
            analyzer_inputs::record_preview_compatible(&file, pending),
            alpha.is_empty()
        );
        assert_ne!(graph.has_display(ids[1]), Some(false));
        assert_eq!(
            file.presentation_at_or_after(pending.track_id, pending.pts_ms),
            Some(ids[1])
        );
    }
}

#[test]
fn missing_direct_colour_is_not_an_embedded_alpha_declaration() {
    use analyzer_inputs::ingest::mp4::Mp4Av2Plane;

    let (x1, _) = x1_key_and_delta();
    let x0 = &IVF[46..286];
    for (a, b) in [(x0, x1.as_slice()), (x1.as_slice(), x0)] {
        for pixels in [false, true] {
            let entry = layered_entry(None, pixels, Some((2, false)));
            for switched in [false, true] {
                let s = layered_file_with(entry.clone(), &[a, a, b], &[1, 2, 3], |table| {
                    if switched {
                        table.stsd.entries.push(entry.clone());
                        third_in_new_description(table);
                    }
                });
                let ids = sample_ids(&s);
                let last = s.mp4_record(ids[2]).unwrap();
                assert_eq!(last.av2_direct_layer.is_some(), switched);
                assert_eq!(
                    analyzer_inputs::ingest::video_color(&s, ids[2]).is_some(),
                    switched
                );
                assert_eq!(last.status == Mp4DescriptionStatus::Invalid, !switched);
                assert_eq!(
                    s.diagnostics
                        .iter()
                        .any(|d| d.code == "MP4_AV2_INVALID" && d.frame_id == Some(ids[2])),
                    !switched
                );
                assert!(
                    !s.diagnostics
                        .iter()
                        .any(|d| d.code == "MP4_AV2_EMBEDDED_ALPHA")
                );
                assert_eq!(
                    s.mp4_av2_plane(s.presentation().displays()[2].id),
                    Mp4Av2Plane::Independent
                );
                let range = ExportRange {
                    start_frame: 0,
                    end_frame: s.frames.len() - 1,
                    snap_to_gop_idr: true,
                };
                assert_eq!(s.export_plan(range).is_ok(), switched);
            }
        }
    }
}

#[test]
fn embedded_alpha_without_a_resolved_direct_layer_cannot_fall_back_to_opaque() {
    use analyzer_inputs::{MovieInventory, ingest::mp4::Mp4Av2Plane};
    let [_, _, _, mask] = layer_pair_samples(Auxiliary::Alpha);
    let s = layered_file(layered_entry(None, true, Some((2, false))), &[&mask], &[1]);
    let id = sample_ids(&s)[0];
    assert!(
        s.diagnostics
            .iter()
            .any(|d| d.code == "MP4_AV2_EMBEDDED_ALPHA" && d.frame_id == Some(id))
    );
    assert_eq!(
        s.mp4_record(id).unwrap().status,
        Mp4DescriptionStatus::Invalid
    );
    assert!(!analyzer_inputs::record_preview_compatible(
        &s,
        s.frame(id).unwrap()
    ));
    let graph = s.presentation();
    assert_eq!(graph.displays().len(), 1, "{:?}", s.diagnostics);
    assert_eq!(
        s.mp4_av2_plane(graph.displays()[0].id),
        Mp4Av2Plane::MissingOrAmbiguousOpacity
    );
}

#[test]
fn losing_the_direct_binding_cannot_silently_drop_a_previous_alpha_pair() {
    use analyzer_inputs::ingest::mp4::Mp4Av2Plane;
    let pair = [&auxiliary_lcr(Auxiliary::Alpha)[..], &TIP[8..86]].concat();
    let (plain, _) = x1_key_and_delta();
    let s = layered_file(
        layered_entry(None, true, Some((2, false))),
        &[&pair, &plain, &pair],
        &[1, 2, 3],
    );
    let ids = sample_ids(&s);
    assert!(s.mp4_av2_embedded_alpha(ids[0]).is_some());
    assert!(s.mp4_av2_embedded_alpha(ids[2]).is_some());
    assert!(s.mp4_record(ids[1]).unwrap().av2_direct_layer.is_none());
    assert_eq!(
        s.mp4_av2_plane(s.presentation().displays()[2].id),
        Mp4Av2Plane::MissingOrAmbiguousOpacity
    );
    assert!(!analyzer_inputs::record_preview_compatible(
        &s,
        s.frame(ids[1]).unwrap()
    ));
}

#[test]
fn embedded_alpha_correspondence_follows_composition_instructions_across_sparse_releases() {
    use analyzer_inputs::{MovieInventory, ingest::mp4::Mp4Av2Plane, presentation::PictureId};
    let [key, pending, colour_restart, mask_restart] = layer_pair_samples(Auxiliary::Alpha);
    for switch in [false, true] {
        let entry = layered_entry(None, true, Some((2, false)));
        let s = layered_file_with(
            entry.clone(),
            &[&key, &pending, &colour_restart, &mask_restart],
            &[1, 3],
            |table| {
                if switch {
                    table.stsd.entries.push(entry);
                    third_in_new_description(table);
                }
            },
        );
        let ids = sample_ids(&s);
        let graph = s.presentation();
        assert_eq!(graph.displays().len(), 6, "{:?}", s.diagnostics);
        let event = |p| graph.reconstruction_display(PictureId(p)).unwrap();
        for (picture, trigger) in [(2, ids[2]), (3, ids[3])] {
            let d = event(picture);
            assert_eq!(graph.action(d.trigger).unwrap().record, trigger);
            assert_eq!(s.display_clock_record(d.id), Some(ids[1]));
            assert_eq!(s.display_time(d.id), s.frame_time(ids[1]));
        }
        assert_eq!(
            s.mp4_av2_plane(event(2).id),
            Mp4Av2Plane::Colour {
                opacity: event(3).id
            }
        );
        assert_eq!(
            s.mp4_av2_plane(event(3).id),
            Mp4Av2Plane::Auxiliary(AuxiliaryPlane::Alpha)
        );
        // The new colour has no opacity instruction in its own sample.
        // A fresh au02 has no local declaration from the absent stream.
        // The old pair above still belongs to the previous description.
        assert_eq!(
            s.mp4_av2_plane(event(4).id),
            if switch {
                Mp4Av2Plane::Independent
            } else {
                Mp4Av2Plane::MissingOrAmbiguousOpacity
            }
        );
        assert_eq!(graph.displays_for_record(ids[3]).count(), 0);
        assert_eq!(graph.has_display(ids[3]), Some(false));
    }
}

#[test]
fn in_band_masks_survive_a_file_copy_even_when_their_display_is_ambiguous() {
    const DATA: &[u8] = include_bytes!("../av2-alpha-sparse.obu");
    let s = layered_file(
        layered_entry(None, true, Some((2, false))),
        &[&DATA[2..367], &DATA[369..682], &DATA[684..]],
        &[1, 2, 3],
    );
    let clip = remux_all_layers(&s);
    assert_eq!(annex_b(&clip), DATA);
    assert_eq!(clip.presentation().pictures().len(), 7);
    assert_eq!(clip.presentation().displays().len(), 7);
}

// Replace only the first LCR of the AVM scalable example. Its M1
// auxiliary type starts at the low nibble of byte 10.
fn auxiliary_lcr(role: Auxiliary) -> [u8; 14] {
    let code = role.as_u8();
    [
        13,
        0x40,
        4,
        0,
        0x10,
        3,
        0x10,
        0,
        0x18,
        0x10,
        0x10 | (code >> 4),
        code << 4,
        0x1c,
        0x40,
    ]
}

#[test]
fn av2_auxiliary_lcr_keeps_all_layers_but_only_presents_the_texture() {
    use analyzer_inputs::ingest::mp4::Mp4Av2Plane as Plane;
    for (role, plane) in [
        (Auxiliary::Depth, AuxiliaryPlane::Depth),
        (Auxiliary::Segmentation, AuxiliaryPlane::Segmentation),
        (Auxiliary::GainMap, AuxiliaryPlane::GainMap),
    ] {
        let lcr = &auxiliary_lcr(role);
        let in_band = [lcr, &TIP[8..86]].concat();
        let out = [&[0, 2][..], lcr, &TIP[8..42]].concat();
        for (config, key) in [
            (None, &in_band[..]),
            (Some(out.clone()), &TIP[42..86]),
            (Some(out), &in_band),
        ] {
            let mut entry = layered_entry(config, true, Some((2, false)));
            if let SampleEntry::Av2 { visual, .. } = &mut entry {
                *visual = VisualSampleEntryHeader::new(64, 64);
            }
            let s = layered_file(entry, &[key, &TIP[88..113], &TIP[115..]], &[1]);
            for file in [&s, &remux_all_layers(&s)] {
                let g = file.presentation();
                assert_eq!(g.displays().len(), 6, "{:?}", file.diagnostics);
                for i in [0, 2, 4] {
                    let texture = &g.displays()[i];
                    let auxiliary = &g.displays()[i + 1];
                    let record = g.action(texture.trigger).unwrap().record;
                    assert_eq!(g.displays_for_record(record).collect::<Vec<_>>(), [texture]);
                    assert_eq!(g.auxiliary_plane(auxiliary.id), Some(plane));
                    assert_eq!(file.mp4_av2_plane(auxiliary.id), Plane::Auxiliary(plane));
                    assert_eq!(file.mp4_av2_plane(texture.id), Plane::Independent);
                    assert!(file.mp4_av2_embedded_alpha(record).is_none());
                    assert!(analyzer_inputs::record_preview_compatible(
                        file,
                        file.frame(record).unwrap()
                    ));
                }
                assert_eq!(annex_b(file), [&TIP[..2], lcr, &TIP[8..]].concat());
            }
        }
    }
}

#[test]
fn av2_auxiliary_lcr_follows_the_original_instruction_through_sparse_replacement() {
    use analyzer_inputs::{ingest::mp4::Mp4Av2Plane as Plane, presentation::PictureId};
    let [key, pending, texture, _] = layer_pair_samples(Auxiliary::Depth);
    let [_, _, _, segmentation] = layer_pair_samples(Auxiliary::Segmentation);
    // No pixi or colr. X1's pending depth picture is released at its new
    // CLK, whose LCR reuses the same ID for a segmentation mask.
    let s = layered_file(
        layered_entry(None, false, None),
        &[&key, &pending, &texture, &segmentation],
        &[1, 3],
    );
    let ids = sample_ids(&s);
    let graph = s.presentation();
    assert_eq!(graph.displays().len(), 6, "{:?}", s.diagnostics);
    let event = |p| graph.reconstruction_display(PictureId(p)).unwrap();
    assert_eq!(
        s.mp4_av2_plane(event(1).id),
        Plane::Auxiliary(AuxiliaryPlane::Depth)
    );
    assert_eq!(
        s.mp4_av2_plane(event(3).id),
        Plane::Auxiliary(AuxiliaryPlane::Depth)
    );
    assert_eq!(s.mp4_av2_plane(event(4).id), Plane::Independent);
    assert_eq!(
        s.mp4_av2_plane(event(5).id),
        Plane::Auxiliary(AuxiliaryPlane::Segmentation)
    );
    assert!(!allows_colour_preview(&s, event(3).id));
    assert!(allows_colour_preview(&s, event(4).id));
    assert!(!allows_colour_preview(&s, event(5).id));
    assert_eq!(graph.action(event(3).trigger).unwrap().record, ids[3]);
    assert_eq!(s.display_clock_record(event(3).id), Some(ids[1]));
    assert_eq!(graph.displays_for_record(ids[3]).count(), 0);
    assert_eq!(graph.has_display(ids[3]), Some(false));
    let pending = s.frame(ids[1]).unwrap();
    assert_eq!(s.display_clock_record(event(2).id), Some(ids[1]));
    assert_ne!(graph.has_display(ids[1]), Some(false));
    assert_eq!(
        s.presentation_at_or_after(pending.track_id, pending.pts_ms),
        Some(ids[1])
    );
    assert!(!analyzer_inputs::record_preview_compatible(
        &s,
        s.frame(ids[3]).unwrap()
    ));
}

fn ivf_with_units(size: [u8; 4], records: &[&[u8]]) -> Vec<u8> {
    let mut ivf = IVF[..32].to_vec();
    ivf[12..16].copy_from_slice(&size);
    ivf[24..28].copy_from_slice(&(records.len() as u32).to_le_bytes());
    for (i, unit) in records.iter().enumerate() {
        ivf.extend_from_slice(&(unit.len() as u32).to_le_bytes());
        ivf.extend_from_slice(&(i as u64).to_le_bytes());
        ivf.extend_from_slice(unit);
    }
    ivf
}

#[test]
fn an_ivf_auxiliary_does_not_suppress_an_unassembled_tail_clock() {
    let [_, _, _, auxiliary] = layer_pair_samples(Auxiliary::Depth);
    // Only X1 has an SH. The final X0 delta cannot be assembled.
    let td = &IVF[44..46];
    let key = [td, &auxiliary].concat();
    for tail in [&[][..], &IVF[298..530]] {
        let data = ivf_with_units([128, 0, 96, 0], &[&[&key[..], tail].concat()]);
        let file = Inputs::from_bytes("view.ivf", data.into(), None).unwrap();
        let graph = file.presentation();
        assert_eq!(graph.displays().len(), 1, "{:?}", file.diagnostics);
        let aux = graph.displays()[0];
        assert_eq!(graph.auxiliary_plane(aux.id), Some(AuxiliaryPlane::Depth));
        let id = graph.display_instruction(aux.id).unwrap().record;
        assert_eq!(
            graph.has_display(id),
            tail.is_empty().then_some(false),
            "{:?}",
            file.diagnostics
        );
    }
}

#[test]
fn av2_auxiliary_roles_follow_the_selected_frame_in_obu_and_ivf() {
    use std::path::Path;

    for (code, plane) in [
        (0, AuxiliaryPlane::Alpha),
        (1, AuxiliaryPlane::Depth),
        (2, AuxiliaryPlane::Segmentation),
        (3, AuxiliaryPlane::GainMap),
        (137, AuxiliaryPlane::Unspecified(137)),
        (203, AuxiliaryPlane::Reserved(203)),
        (2, AuxiliaryPlane::Conflicting),
    ] {
        let mut local = auxiliary_lcr(code.into());
        let mut key = TIP[..2].to_vec();
        if plane == AuxiliaryPlane::Conflicting {
            // Global record 1 declares depth. The referencing local record
            // gives M1 a different role. Both are visible in the bitstream.
            local[2] = 0x24;
            key.extend_from_slice(&[20, 0xc0, 31, 0x20, 0, 0, 0, 0x48, 2, 0, 9]);
            key.extend_from_slice(&auxiliary_lcr(Auxiliary::Depth)[4..]);
        }
        key.extend_from_slice(&local);
        key.extend_from_slice(&TIP[8..86]);
        let units = [&key[..], &TIP[86..113], &TIP[113..]];
        let ivf = ivf_with_units([64, 0, 64, 0], &units);
        for (name, data) in [("layers.av2", units.concat()), ("layers.ivf", ivf)] {
            let file = Inputs::from_bytes(name, data.into(), Some(Path::new(name))).unwrap();
            let graph = file.presentation();
            assert_eq!(
                graph.displays().len(),
                6,
                "{name} {plane:?} {:?}",
                file.diagnostics
            );
            for i in [0, 2, 4] {
                let texture = &graph.displays()[i];
                let aux = &graph.displays()[i + 1];
                assert_eq!(graph.auxiliary_plane(texture.id), None);
                assert_eq!(graph.picture_plane(texture.target.unwrap()), None);
                assert_eq!(graph.auxiliary_plane(aux.id), Some(plane), "{name}");
                assert_eq!(
                    graph.picture_plane(aux.target.unwrap()),
                    Some(plane),
                    "{name}"
                );
                let record = graph.display_instruction(aux.id).unwrap().record;
                assert!(!graph.displays_for_record(record).any(|e| e.id == aux.id));
                if matches!(plane, AuxiliaryPlane::Depth | AuxiliaryPlane::Segmentation) {
                    assert!(allows_colour_preview(&file, texture.id));
                    assert!(!allows_colour_preview(&file, aux.id));
                }
            }
        }
    }
}

#[test]
fn av2_auxiliary_lcr_uses_the_global_record_alone_or_with_a_matching_local_record() {
    use analyzer_inputs::ingest::mp4::Mp4Av2Plane;
    // Global LCR 1, X0 only, constrained DOH, nine-byte layer payload.
    // AVM 1.0.0 emits the same six pictures with either declaration.
    let mut local = auxiliary_lcr(Auxiliary::Depth);
    local[2] = 0x24; // Local record 1 references global record 1.
    let header = [20, 0xc0, 31, 0x20, 0, 0, 0, 0x48, 2, 0, 9];
    for local_obu in [&[][..], &local] {
        let key = [&header[..], &local[4..], local_obu, &TIP[8..86]].concat();
        let s = layered_file(
            layered_entry(None, false, None),
            &[&key, &TIP[88..113], &TIP[115..]],
            &[1],
        );
        let g = s.presentation();
        assert_eq!(g.displays().len(), 6, "{:?}", s.diagnostics);
        for i in [1, 3, 5] {
            assert_eq!(
                s.mp4_av2_plane(g.displays()[i].id),
                Mp4Av2Plane::Auxiliary(AuxiliaryPlane::Depth)
            );
        }
    }
}

#[test]
fn av2_auxiliary_lcr_uses_only_selected_configuration_and_rejects_mismatched_copies() {
    use analyzer_inputs::ingest::mp4::Mp4Av2Plane;
    let mut dormant = auxiliary_lcr(Auxiliary::Depth);
    dormant[2] = 8; // Local ID 2. The sequence selects the unannotated ID 1.
    let entry = |record| layered_entry(Some(record), true, Some((2, false)));
    let config = [&[0, 3][..], &dormant, &TIP[2..42]].concat();
    let s = layered_file(entry(config), &[&TIP[42..86]], &[1]);
    let id = sample_ids(&s)[0];
    assert_eq!(
        s.presentation().displays_for_record(id).count(),
        2,
        "{:?}",
        s.diagnostics
    );
    assert!(
        s.presentation()
            .displays()
            .iter()
            .all(|e| s.mp4_av2_plane(e.id) == Mp4Av2Plane::Independent)
    );

    // A sample cannot introduce a different auxiliary type for the same ID
    // under av02, even if the replacement would be valid in au02.
    let config = [&[0, 2][..], &auxiliary_lcr(Auxiliary::Depth), &TIP[8..42]].concat();
    let wrong = [&auxiliary_lcr(Auxiliary::Segmentation)[..], &TIP[8..86]].concat();
    let rejected = layered_file(entry(config), &[&wrong], &[1]);
    assert!(rejected.presentation().displays().is_empty());
    assert!(
        rejected
            .diagnostics
            .iter()
            .any(|d| d.code == "MP4_AV2_INVALID")
    );
}

#[test]
fn av2_auxiliary_lcr_tracks_a_stream_across_physical_x_reassignment() {
    use analyzer_inputs::ingest::mp4::Mp4Av2Plane;
    // Stream 1 is initially X1. Activate local record 1 for its
    // monochrome sequence, without annotating the texture in stream 0.
    let mut sequence = RESTART[251..276].to_vec();
    sequence[5] |= 0x08;
    let depth = x1_auxiliary_lcr(Auxiliary::Depth);
    let key = [&RESTART[2..251], &depth, &sequence, &RESTART[276..291]].concat();
    let mut msdo = RESTART[2..11].to_vec();
    msdo[4] = 0x42; // Stream 0 now reuses X1 for a fresh unannotated CLK.
    msdo[6] = 4; // Stream 1 continues at X2 without repeating its LCR.
    let restart = [msdo, x1_key_and_delta().0].concat();
    let mut inter = RESTART[525..544].to_vec();
    inter[2] = 2;
    let s = layered_file(
        layered_entry(None, false, None),
        &[&key, &restart, &inter],
        &[1],
    );
    let ids = sample_ids(&s);
    let g = s.presentation();
    let d = g.displays();
    assert_eq!(d.len(), 4, "{:?}", s.diagnostics);
    assert_eq!(
        s.mp4_av2_plane(d[1].id),
        Mp4Av2Plane::Auxiliary(AuxiliaryPlane::Depth)
    );
    assert_eq!(s.mp4_av2_plane(d[2].id), Mp4Av2Plane::Independent);
    assert_eq!(
        s.mp4_av2_plane(d[3].id),
        Mp4Av2Plane::Auxiliary(AuxiliaryPlane::Depth)
    );
    // The unannotated texture and the monochrome depth plane are both
    // viewable after the latter moves to a different physical layer.
    for event in d {
        assert!(allows_colour_preview(&s, event.id));
    }
    assert_eq!(g.displays_for_record(ids[1]).count(), 1);
    assert_eq!(g.displays_for_record(ids[2]).count(), 0);
}

#[test]
fn embedded_alpha_allows_complete_annex_b_but_not_an_unrepresentable_av02_remux() {
    let lcr = &auxiliary_lcr(Auxiliary::Alpha);
    let config = [&[0, 2][..], lcr, &TIP[8..42]].concat();
    let s = layered_file(
        layered_entry(Some(config), true, Some((2, false))),
        &[&TIP[42..86], &TIP[88..113], &TIP[115..]],
        &[1],
    );
    assert_eq!(annex_b(&s), [&TIP[..2], lcr, &TIP[8..]].concat());
    let range = ExportRange {
        start_frame: 0,
        end_frame: s.frames.len() - 1,
        snap_to_gop_idr: true,
    };
    let error = s.export_plan(range).unwrap_err();
    let mut cause: &dyn std::error::Error = &error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    assert!(cause.to_string().contains("embedded alpha"), "{error:?}");
    assert!(export_sample_bytes(&s, range).is_err());
}

#[test]
fn a_continuous_description_change_releases_both_streams_pending_displays() {
    let (a, b) = x1_key_and_delta();
    let key = [&RESTART[2..11], &IVF[46..286], &a].concat();
    let pending = [&IVF[300..530], &b].concat();
    for switched in [false, true] {
        let s = layered_file_with(
            layered_entry(None, false, None),
            &[&key, &pending, &key],
            &[1, 3],
            |stbl| {
                if switched {
                    stbl.stsd
                        .entries
                        .push(layered_entry(None, false, Some((2, false))));
                    third_in_new_description(stbl);
                }
            },
        );
        let ids = sample_ids(&s);
        assert_eq!(ids.len(), 3);
        assert_eq!(
            s.mp4_av2_declaration(ids[0]) != s.mp4_av2_declaration(ids[2]),
            switched
        );
        if !switched {
            let td = &TIP[..2];
            assert_eq!(annex_b(&s), [td, &key, td, &pending, td, &key].concat());
        }
        let graph = s.presentation();
        assert_eq!(graph.pictures().len(), 6, "{:?}", s.diagnostics);
        assert_eq!(graph.displays().len(), 6, "{switched} {:?}", s.diagnostics);
        assert_eq!(remux_all_layers(&s).presentation().displays().len(), 6);
        // A continued MSDO keeps both streams in the same CMVS. The two
        // CLKs share a sample but each releases only its own older picture.
        let trigger = |picture: usize| {
            graph
                .displays()
                .iter()
                .find(|d| d.target == Ok(graph.pictures()[picture].id))
                .unwrap()
                .trigger
        };
        let x0 = graph.pictures()[4].producer;
        let x1 = graph.pictures()[5].producer;
        assert_ne!(x0, x1);
        assert_eq!(trigger(2), x0, "X0, switched={switched}");
        assert_eq!(trigger(3), x1, "X1, switched={switched}");
        let mut producers = Vec::new();
        for display in graph.displays() {
            let picture = graph.picture(display.target.unwrap()).unwrap();
            let producer = graph.action(picture.producer).unwrap().record;
            assert_eq!(s.display_time(display.id), s.frame_time(producer));
            producers.push(producer);
        }
        producers.sort_unstable_by_key(|id| id.0);
        assert!(
            producers
                .into_iter()
                .eq(ids.into_iter().flat_map(|id| [id, id]))
        );
    }
}

#[test]
fn complete_av2_keeps_multistream_constraints_across_descriptions() {
    let (a, b) = x1_key_and_delta();
    let key = [&RESTART[2..11], &IVF[46..286], &a].concat();
    let pending = [&IVF[300..530], &b].concat();
    let mut changed = key.clone();
    // Both sequence headers change monotonic_output_order_flag. The
    // unchanged MSDO does not start a new coded multistream sequence.
    for position in [9 + 5, 9 + (286 - 46) + 6] {
        assert_eq!(changed[position], 0x19);
        changed[position] |= 0x40;
    }
    for switched in [false, true] {
        let movie = |last: &[u8]| {
            layered_bytes(
                layered_entry(None, false, None),
                &[&key, &pending, last],
                &[1, 3],
                |stbl| {
                    if switched {
                        stbl.stsd
                            .entries
                            .push(layered_entry(None, false, Some((2, false))));
                        third_in_new_description(stbl);
                    }
                },
            )
        };
        let good = complete_av2(movie(&key)).unwrap();
        assert_eq!(good.presentation().displays().len(), 6);
        assert!(
            complete_av2(movie(&changed)).is_err(),
            "switched={switched}"
        );
    }
}

#[test]
fn an_unchanged_msdo_defers_each_pending_display_until_its_own_stream_restarts() {
    use analyzer_inputs::presentation::PictureId;

    // §§7.3.2, 7.4.3. The same MSDO keeps the multistream sequence
    // open. Only X0 has a CLK in sample 3. X1 does not return until 4.
    let (x1_key, x1_delta) = x1_key_and_delta();
    let msdo = &RESTART[2..11];
    let x0_key = &IVF[46..286];
    let key = [msdo, x0_key, &x1_key].concat();
    let pending = [&IVF[300..530], &x1_delta].concat();
    let restart0 = [msdo, x0_key].concat();
    let restart1 = [msdo, &x1_key].concat();
    for switched in [false, true] {
        let s = layered_file_with(
            layered_entry(None, false, None),
            &[&key, &pending, &restart0, &restart1],
            if switched { &[1, 3] } else { &[1] },
            |stbl| {
                if switched {
                    stbl.stsd.entries.push(layered_entry(None, false, None));
                    third_in_new_description(stbl);
                }
            },
        );
        let ids = sample_ids(&s);
        assert_eq!(ids.len(), 4);
        assert_eq!(
            s.mp4_av2_declaration(ids[1]) != s.mp4_av2_declaration(ids[2]),
            switched
        );
        assert_eq!(remux_all_layers(&s).presentation().displays().len(), 6);
        let graph = s.presentation();
        assert_eq!(graph.pictures().len(), 6, "{:?}", s.diagnostics);
        assert_eq!(graph.displays().len(), 6, "{:?}", s.diagnostics);
        for (picture, trigger) in [(PictureId(2), ids[2]), (PictureId(3), ids[3])] {
            let release = graph
                .displays()
                .iter()
                .find(|d| d.target == Ok(picture))
                .unwrap();
            assert_eq!(
                graph.action(release.trigger).unwrap().record,
                trigger,
                "{switched} {picture:?}"
            );
            assert_eq!(s.display_time(release.id), s.frame_time(ids[1]));
        }
    }
}

#[test]
fn a_file_only_operating_point_on_a_delta_uses_the_typed_keys_sequence() {
    use analyzer_inputs::ingest::elementary::{FrameSyntax, assemblies};
    let mut point = FULL_709.to_vec();
    point[4] |= 6 << 5; // Table 6.12, OPSI_MULTIVIEW is file-only.
    let delta = [&point, &IVF[300..530]].concat();
    let s = layered_file(
        layered_entry(None, false, None),
        &[&IVF[46..286], &delta, &IVF[532..551]],
        &[1],
    );
    let ids = sample_ids(&s);
    let frames = assemblies(&s).unwrap().frames();
    assert_eq!(frames.len(), 3, "{:?}", s.diagnostics);
    assert!(s.mp4_config(ids[0]).is_some());
    for (id, frame) in ids[1..].iter().zip(frames.iter().skip(1)) {
        assert!(s.mp4_config(*id).is_none());
        assert_eq!(s.mp4_av2_declaration(*id), s.mp4_av2_declaration(ids[0]));
        let FrameSyntax::Av2 { sequence, .. } = frame.syntax else {
            panic!()
        };
        assert_eq!(s.sub_unit(sequence).unwrap().frame_id, ids[0]);
    }
    assert_eq!(
        annex_b(&s),
        [&IVF[44..286], &TIP[..2], &delta, &IVF[530..551]].concat()
    );
    assert_eq!(annex_b(&remux_all_layers(&s)), annex_b(&s));
}

#[test]
fn physical_direct_layer_follows_a_renumbered_stream_on_a_complete_restart() {
    let s = layered_file(
        layered_entry(None, false, Some((1, true))),
        &[&RESTART[2..291], &CLOSED[114..203]],
        &[1, 2],
    );
    let ids = sample_ids(&s);
    assert_eq!(s.mp4_record(ids[0]).unwrap().av2_direct_layer, Some((0, 0)));
    assert_eq!(
        s.mp4_record(ids[1]).unwrap().av2_direct_layer,
        Some((1, 0)),
        "{:?}",
        s.diagnostics
    );
    assert!(!annex_b(&s).is_empty());
}

#[test]
fn selected_annex_b_preserves_an_embedded_mask_only_with_its_texture() {
    use analyzer_inputs::{ByteSource, InputOptions, formats, ingest::elementary::assemblies};
    // M0 and M1 at T0. The original video carries only M0 in its point.
    let both = [9, 0x48, 1, 0, 0, 3, 0, 0xc4, 0x40, 0x40];
    let key = [&auxiliary_lcr(Auxiliary::Alpha)[..], &both, &TIP[17..86]].concat();
    let mut entry = layered_entry(None, true, Some((2, false)));
    let SampleEntry::Av2 { visual, .. } = &mut entry else {
        unreachable!()
    };
    *visual = VisualSampleEntryHeader::new(64, 64);
    let bytes = layered_bytes(entry, &[&key, &TIP[88..113], &TIP[115..]], &[1], |_| {});
    let complete = InputOptions::default().with_av2_complete_stream();
    let s = complete
        .with_av2_operating_point(InputOptions::parse_av2_operating_point("0:0:0").unwrap())
        .open_source(ByteSource::from_bytes("alpha.mp4", bytes), formats::MP4)
        .unwrap();
    let ids = sample_ids(&s);
    assert_eq!(ids.len(), 3);
    assert!(ids.iter().all(|&id| s.mp4_av2_embedded_alpha(id).is_some()));
    let raw = annex_b(&s);
    assert_eq!(raw, [&TIP[..2], &key, &TIP[86..]].concat());
    let standalone = complete
        .open_source(
            ByteSource::from_bytes("alpha.obu", raw.into()),
            formats::AV2_OBU,
        )
        .unwrap();
    assert_eq!(assemblies(&standalone).unwrap().frames().len(), 6);
    let displays = standalone.presentation().displays();
    assert_eq!(displays.len(), 6);
    for i in [0, 2, 4] {
        assert_eq!(
            standalone.presentation().auxiliary_plane(displays[i].id),
            None
        );
        assert_eq!(
            standalone
                .presentation()
                .auxiliary_plane(displays[i + 1].id),
            Some(AuxiliaryPlane::Alpha)
        );
    }
}
