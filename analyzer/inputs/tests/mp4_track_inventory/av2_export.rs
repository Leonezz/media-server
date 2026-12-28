//! A clip starts at a selected sample. Its physical parameter sources
//! must remain available when the result is opened on its own.

use super::*;
use analyzer_inputs::{ExportRange, FrameId, Inputs, export_sample_bytes};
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
        assert!(s.export_plan(full).is_err());
        let last = ExportRange {
            start_frame: full.end_frame,
            snap_to_gop_idr: false,
            ..full
        };
        assert!(s.export_plan(last.av2_annex_b(track)).is_err());
        let snapped = ExportRange {
            snap_to_gop_idr: true,
            ..last
        };
        let start = spans[*sync.last().unwrap() as usize - 1];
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
    Inputs::from_bytes("layers.mp4", Bytes::from(bytes), None).unwrap()
}

fn sample_ids(s: &analyzer_inputs::AnalysisSession) -> Vec<FrameId> {
    s.frames
        .iter()
        .filter(|f| f.kind != FrameKind::Config)
        .map(|f| f.id)
        .collect()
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
