//! AV2 extraction must consult the selected samples, including ordinary
//! pictures between configuration changes, before creating an output file.

use super::*;
use analyzer_inputs::{AnalysisSession, ExportRange, FrameId};
use mp4_formats::boxes::{
    Av2SampleEntryKind, CompactSampleToGroupBox, MovieFragmentBox, MovieFragmentHeaderBox,
    PixelAspectRatioBox, SampleGroupDescriptionBox, SampleGroupDescriptionEntry,
    SampleGroupMapping, SampleToGroupBox, SampleToGroupEntry, TfhdFlags, TrackFragmentBox,
    TrackFragmentHeaderBox, TrackRunBox, TrunSample,
};

const GRAY: &[u8] = include_bytes!("../../../../codec/av2/tests/data/gray.obu");

fn entry() -> SampleEntry {
    av2_entry(
        Av2SampleEntryKind::Av02,
        [&[0, 0][..], &GRAY[2..24]].concat(),
    )
}

pub(super) fn description(kind: FourCC, default: u32) -> SampleGroupDescriptionBox {
    let payload = match kind {
        FourCC::ILCE => Bytes::from_static(b"\x40"),
        FourCC::SAP => Bytes::from_static(b"\x01"),
        FourCC::CASG => Bytes::from(
            [60i32, 1, 60, 1, 0, 1, 0, 1]
                .into_iter()
                .flat_map(i32::to_be_bytes)
                .collect::<Vec<_>>(),
        ),
        _ => Bytes::from_static(b"\0\0\0\x04\0\0\0\x03"),
    };
    SampleGroupDescriptionBox {
        full_header: FullBoxHeader::new(2, 0),
        grouping_type: kind,
        default_length: Some(payload.len() as u32),
        default_sample_description_index: Some(default),
        entries: vec![SampleGroupDescriptionEntry { payload }],
    }
}

pub(super) fn runs(kind: FourCC, values: &[(u32, u32)]) -> SampleGroupMapping {
    SampleGroupMapping::Runs(SampleToGroupBox {
        full_header: FullBoxHeader::new(0, 0),
        grouping_type: kind,
        grouping_type_parameter: None,
        entries: values
            .iter()
            .map(
                |&(sample_count, group_description_index)| SampleToGroupEntry {
                    sample_count,
                    group_description_index,
                },
            )
            .collect(),
    })
}

pub(super) fn sap_map(parameter: u32, values: &[(u32, u32)]) -> SampleGroupMapping {
    let mut map = runs(FourCC::SAP, values);
    let SampleGroupMapping::Runs(table) = &mut map else {
        unreachable!()
    };
    table.full_header.version = 1;
    table.grouping_type_parameter = Some(parameter);
    map
}

fn compact(raw: &[u8]) -> SampleGroupMapping {
    SampleGroupMapping::Compact(CompactSampleToGroupBox::decode_exact(raw).unwrap())
}

fn samples(session: &AnalysisSession) -> Vec<FrameId> {
    session
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::VideoKey)
        .map(|f| f.id)
        .collect()
}

fn check_selection(
    session: &AnalysisSession,
    first: FrameId,
    last: FrameId,
    group: Option<(FrameId, FourCC)>,
) {
    let track = session.frame(first).unwrap().track_id;
    assert_eq!(session.mp4_required_visual_group(track, first, last), group);
    let range = ExportRange {
        start_frame: first.0 as usize,
        end_frame: last.0 as usize,
        snap_to_gop_idr: false,
    };
    if let Some(blocked @ (_, FourCC::ILCE)) = group {
        return check_blocked(session, first, last, blocked);
    }
    let stream = session.export_plan(range.av2_annex_b(track));
    if let Some((id, kind)) = group {
        let error = stream.unwrap_err().to_string();
        assert!(
            error.contains(&kind.to_string()) && error.contains(&format!("#{}", id.0)),
            "{error}"
        );
    } else {
        stream.unwrap();
    }
    // A flat output can preserve the two visual properties independently.
    session.export_plan(range).unwrap();
    let data = analyzer_inputs::export_sample_bytes(session, range).unwrap();
    let replay = analyzer_inputs::Inputs::from_bytes("clip.mp4", data, None).unwrap();
    let source: Vec<_> = samples(session)
        .into_iter()
        .filter(|&id| (first..=last).contains(&id))
        .collect();
    let output = samples(&replay);
    assert_eq!(source.len(), output.len());
    for (input, saved) in source.into_iter().zip(output) {
        let properties = |s: &AnalysisSession, id| {
            s.mp4_visual_groups(id).map(|g| {
                assert_eq!(g.unsupported, None);
                (
                    g.pixel_aspect_ratio.map(|p| p.entry),
                    g.clean_aperture.map(|p| p.entry),
                )
            })
        };
        assert_eq!(properties(session, input), properties(&replay, saved));
        let payload = |s: &AnalysisSession, id| {
            s.source
                .slice_bytes(s.frame(id).unwrap().payload_range.clone())
                .unwrap()
        };
        assert_eq!(payload(session, input), payload(&replay, saved));
    }
}

fn check_blocked(
    session: &AnalysisSession,
    first: FrameId,
    last: FrameId,
    (id, kind): (FrameId, FourCC),
) {
    let track = session.frame(first).unwrap().track_id;
    assert_eq!(
        session.mp4_required_visual_group(track, first, last),
        Some((id, kind))
    );
    let range = ExportRange {
        start_frame: first.0 as usize,
        end_frame: last.0 as usize,
        snap_to_gop_idr: false,
    };
    for result in [
        session.export_plan(range),
        session.export_plan(range.av2_annex_b(track)),
    ] {
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains(&kind.to_string()) && error.contains(&format!("#{}", id.0)),
            "{error}"
        );
    }
}

#[test]
fn default_without_mapping_applies_only_if_nonzero() {
    let kind = FourCC::PASR;
    for default in [0, 1] {
        let session = video_file(entry(), &[&GRAY[24..]], |stbl| {
            stbl.sgpd.push(description(kind, default));
        });
        let frame = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        check_selection(
            &session,
            frame.id,
            frame.id,
            (default != 0).then_some((frame.id, kind)),
        );
    }
}

#[test]
fn only_referenced_groups_apply_to_the_selected_range() {
    for kind in [FourCC::ILCE, FourCC::PASR, FourCC::CASG] {
        let session = video_file(entry(), &[&GRAY[24..]; 4], |stbl| {
            stbl.sgpd.push(description(kind, 1));
            // The last sample inherits the default. Explicit zeros do not.
            stbl.sbgp.push(runs(kind, &[(1, 0), (1, 1), (1, 0)]));
        });
        let ids = samples(&session);
        assert_eq!(ids.len(), 4);
        check_selection(&session, ids[0], ids[0], None);
        check_selection(&session, ids[0], ids[2], Some((ids[1], kind)));
        check_selection(&session, ids[2], ids[2], None);
        check_selection(&session, ids[2], ids[3], Some((ids[3], kind)));
        assert_eq!(
            session.mp4_required_visual_group(TrackId(1), ids[0], ids[3]),
            None
        );
        assert_eq!(
            session.mp4_required_visual_group(TrackId(0), ids[3], ids[1]),
            None
        );
    }
}

#[test]
fn compact_cycles_repeat_without_overwriting_a_second_group_or_an_unmapped_tail() {
    let s = video_file(entry(), &[&GRAY[24..]; 7], |stbl| {
        stbl.sgpd.push(description(FourCC::ILCE, 0));
        stbl.sgpd.push(description(FourCC::PASR, 0));
        stbl.sbgp
            .push(compact(b"\0\0\0\0pasr\0\0\0\x02\x25\x11\x01\x10"));
        stbl.sbgp.push(runs(FourCC::ILCE, &[(2, 0), (1, 1)]));
    });
    let ids = samples(&s);
    assert_eq!(ids.len(), 7);
    for (i, id) in ids.into_iter().enumerate() {
        let kind = match i {
            1 | 3 | 5 => Some(FourCC::PASR),
            2 => Some(FourCC::ILCE),
            _ => None,
        };
        check_selection(&s, id, id, kind.map(|k| (id, k)));
    }
}

#[test]
fn unregistered_hdr_group_names_do_not_act_as_visual_entry_boxes() {
    for kind in [FourCC::CLLI, FourCC::MDCV] {
        let s = video_file(entry(), &[&GRAY[24..]], |stbl| {
            stbl.sgpd.push(description(kind, 1));
        });
        let id = samples(&s)[0];
        check_selection(&s, id, id, None);
    }
}

#[test]
fn subtype_maps_are_combined_and_a_duplicate_subtype_cannot_hide_a_mapping() {
    let kind = FourCC::PASR;
    for subtype in [1, 2] {
        let s = video_file(entry(), &[&GRAY[24..]; 3], |stbl| {
            stbl.sgpd.push(description(kind, 0));
            let SampleGroupMapping::Runs(mut map) = runs(kind, &[(1, 0), (1, 1)]) else {
                unreachable!()
            };
            map.grouping_type_parameter = Some(subtype);
            stbl.sbgp.push(SampleGroupMapping::Runs(map));
            stbl.sbgp
                .push(compact(b"\0\0\0\x40pasr\0\0\0\x01\0\0\0\x01\x33\0\x10"));
        });
        let ids = samples(&s);
        if subtype == 1 {
            check_blocked(&s, ids[0], ids[0], (ids[0], kind));
        } else {
            check_selection(&s, ids[0], ids[0], None);
        }
        for &id in &ids[1..] {
            check_blocked(&s, id, id, (id, kind));
        }
    }
}

#[test]
fn incompatible_or_dangling_assignments_cannot_export_as_unmapped_samples() {
    let kind = FourCC::ILCE;
    for case in 0..4 {
        let s = video_file(entry(), &[&GRAY[24..]], |stbl| {
            let mut table = description(kind, 0);
            if case == 0 {
                table.full_header.flags = 2;
            }
            if case != 1 {
                stbl.sgpd.push(table);
            }
            stbl.sbgp.push(runs(
                kind,
                &[match case {
                    0 => (1, 0), // static_mapping excludes explicit maps
                    1 => (1, 1), // absent description
                    2 => (1, 2), // dangling description
                    _ => (2, 0), // longer than the track
                }],
            ));
        });
        let id = samples(&s)[0];
        check_selection(&s, id, id, Some((id, kind)));
    }
}

#[test]
fn any_entry_with_pasp_conflicts_with_an_active_pasr_in_the_same_track() {
    let s = video_file(entry(), &[&GRAY[24..]; 2], |stbl| {
        let mut alternate = entry();
        let SampleEntry::Av2 { pasp, .. } = &mut alternate else {
            unreachable!()
        };
        *pasp = Some(PixelAspectRatioBox {
            h_spacing: 4,
            v_spacing: 3,
        });
        stbl.stsd.entries.push(alternate);
        stbl.sgpd.push(description(FourCC::PASR, 0));
        stbl.sbgp.push(runs(FourCC::PASR, &[(1, 0), (1, 1)]));
    });
    let id = samples(&s)[0];
    check_blocked(&s, id, id, (id, FourCC::PASR));
}

fn init(default: u32) -> Vec<u8> {
    let mut stbl = single_stbl(entry(), vec![], 40, 0);
    stbl.sgpd.push(description(FourCC::PASR, default));
    init_with_table(stbl)
}

pub(super) fn init_with_table(stbl: SampleTableBox) -> Vec<u8> {
    let movie = MovieBox {
        mvhd: MovieHeaderBox {
            next_track_id: 2,
            ..Default::default()
        },
        tracks: vec![make_track(
            TrackHeaderBox::default_video(1, 64, 64, 0),
            HandlerType::Video,
            "Video",
            *b"und",
            1000,
            0,
            stbl,
        )],
        mvex: Some(MovieExtendsBox {
            mehd: None,
            trexs: vec![TrackExtendsBox {
                full_header: FullBoxHeader::new(0, 0),
                track_id: 1,
                default_sample_description_index: 1,
                default_sample_duration: 40,
                default_sample_size: GRAY[24..].len() as u32,
                default_sample_flags: SampleFlags::keyframe(),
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

fn fragment(wire: &mut Vec<u8>, seq: u32, edit: impl FnOnce(&mut TrackFragmentBox)) {
    let mut movie = MovieFragmentBox {
        mfhd: MovieFragmentHeaderBox {
            full_header: FullBoxHeader::new(0, 0),
            sequence_number: seq,
        },
        pssh: vec![],
        trafs: vec![TrackFragmentBox {
            tfhd: TrackFragmentHeaderBox {
                full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
                track_id: 1,
                base_data_offset: None,
                sample_description_index: None,
                default_sample_duration: None,
                default_sample_size: None,
                default_sample_flags: None,
            },
            tfdt: None,
            truns: (0..2)
                .map(|i| TrackRunBox {
                    full_header: FullBoxHeader::new(0, 0),
                    sample_count: 1,
                    data_offset: (i == 0).then_some(0),
                    first_sample_flags: None,
                    samples: vec![TrunSample::default()],
                })
                .collect(),
            sdtp: None,
            sbgp: vec![],
            sgpd: vec![],
            saiz: vec![],
            saio: vec![],
            senc: None,
        }],
    };
    edit(&mut movie.trafs[0]);
    let offset = encode_box(FourCC::MOOF, &movie).unwrap().len() + 8;
    movie.trafs[0].truns[0].data_offset = Some(offset as i32);
    wire.extend(encode_box(FourCC::MOOF, &movie).unwrap());
    wire.extend(encode_raw_box(FourCC::MDAT, &[&GRAY[24..]; 2].concat()).unwrap());
}

pub(super) fn clip_table(s: &AnalysisSession, range: ExportRange) -> SampleTableBox {
    clip_movie(s, range).tracks.remove(0).mdia.minf.stbl
}

pub(super) fn clip_movie(s: &AnalysisSession, range: ExportRange) -> MovieBox {
    s.export_plan(range).unwrap();
    let clip = analyzer_inputs::export_sample_bytes(s, range).unwrap();
    let moov = mp4_formats::header::parse_child_boxes(clip)
        .unwrap()
        .into_iter()
        .find(|b| b.header.box_type == FourCC::MOOV)
        .unwrap();
    MovieBox::decode_exact(moov.payload).unwrap()
}

#[test]
fn sap_clip_rebases_fragment_defaults_and_holes_without_making_them_sync_evidence() {
    let mut table = single_stbl(entry(), vec![], 40, 0);
    table.sgpd.push(description(FourCC::SAP, 1));
    let mut wire = init_with_table(table);
    fragment(&mut wire, 1, |_| {});
    fragment(&mut wire, 2, |traf| {
        let mut local = description(FourCC::SAP, 0x10001);
        local.entries[0].payload = Bytes::from_static(b"\x02");
        traf.sgpd.push(local);
        traf.sbgp.push(sap_map(1, &[(2, 0x10001)]));
    });
    fragment(&mut wire, 3, |traf| {
        traf.sbgp.push(sap_map(0, &[(1, 0), (1, 1)]));
        traf.sbgp.push(sap_map(1, &[(2, 0)]));
    });
    let s = analyzer_inputs::Inputs::from_bytes("sap.mp4", wire.into(), None).unwrap();
    let ids = samples(&s);
    assert_eq!(ids.len(), 6, "{:?}", s.diagnostics);
    check_selection(&s, ids[1], ids[5], None);
    let clip = |first: usize, last: usize| {
        clip_table(
            &s,
            ExportRange {
                start_frame: ids[first].0 as usize,
                end_frame: ids[last].0 as usize,
                snap_to_gop_idr: false,
            },
        )
    };
    let out = clip(1, 5);
    assert_eq!(out.sgpd.len(), 1);
    let sgpd = &out.sgpd[0];
    assert_eq!(sgpd.grouping_type, FourCC::SAP);
    assert_eq!(sgpd.default_sample_description_index, None);
    assert_eq!(
        sgpd.entries
            .iter()
            .map(|e| e.payload[0])
            .collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(
        out.sbgp,
        [
            sap_map(0, &[(1, 1), (3, 0), (1, 1)]),
            sap_map(1, &[(1, 0), (2, 2), (2, 0)]),
        ]
    );
    let first = clip(0, 1);
    assert_eq!(first.sgpd[0].entries.len(), 1);
    assert_eq!(first.sbgp, [runs(FourCC::SAP, &[(2, 1)])]);
    let middle = clip(2, 3);
    assert_eq!(middle.sgpd[0].entries[0].payload[0], 2);
    assert_eq!(middle.sbgp, [sap_map(1, &[(2, 1)])]);
}

#[test]
fn sap_clip_expands_only_selected_compact_memberships_on_a_typed_track() {
    let s = video_file(entry(), &[&GRAY[24..]; 6], |stbl| {
        stbl.sgpd.push(description(FourCC::SAP, 0));
        stbl.sbgp
            .push(compact(b"\0\0\0\x40sap \0\0\0\x01\0\0\0\x01\x26\x10"));
    });
    let ids = samples(&s);
    assert_eq!(ids.len(), 6, "{:?}", s.diagnostics);
    check_selection(&s, ids[1], ids[4], None);
    let out = clip_table(
        &s,
        ExportRange {
            start_frame: ids[1].0 as usize,
            end_frame: ids[4].0 as usize,
            snap_to_gop_idr: false,
        },
    );
    assert_eq!(out.sbgp, [sap_map(1, &[(1, 0), (1, 1), (1, 0), (1, 1)])]);
    assert_eq!(out.sgpd[0].entries.len(), 1);
}

#[test]
fn clipping_rebases_local_defaults_and_deduplicates_only_equal_payloads() {
    let mut wire = init(1);
    fragment(&mut wire, 1, |_| {});
    fragment(&mut wire, 2, |traf| {
        let mut ratio = description(FourCC::PASR, 0x10001);
        ratio.entries[0] = SampleGroupDescriptionEntry::try_from(PixelAspectRatioBox {
            h_spacing: 7,
            v_spacing: 5,
        })
        .unwrap();
        traf.sgpd.push(ratio);
        traf.sgpd.push(description(FourCC::CASG, 0x10001));
    });
    fragment(&mut wire, 3, |traf| {
        // This local slot has the same number as the previous one, but
        // its bytes equal the first fragment's track-level default.
        traf.sgpd.push(description(FourCC::PASR, 0));
        traf.sbgp.push(runs(FourCC::PASR, &[(1, 0x10001), (1, 0)]));
        traf.sgpd.push(description(FourCC::CASG, 0));
        traf.sbgp.push(runs(FourCC::CASG, &[(1, 0x10001), (1, 0)]));
    });
    let s = analyzer_inputs::Inputs::from_bytes("two-groups.mp4", wire.into(), None).unwrap();
    let ids = samples(&s);
    assert_eq!(ids.len(), 6);
    check_selection(&s, ids[1], ids[5], Some((ids[1], FourCC::PASR)));
    let out = clip_table(
        &s,
        ExportRange {
            start_frame: ids[1].0 as usize,
            end_frame: ids[5].0 as usize,
            snap_to_gop_idr: false,
        },
    );
    assert_eq!(out.sgpd.len(), 2);
    assert_eq!(out.sgpd[0].entries.len(), 2);
    assert_eq!(out.sgpd[1].entries.len(), 1);
    for table in &out.sgpd {
        assert_eq!(table.default_sample_description_index, None);
        assert_eq!(table.full_header.version, 1);
    }
    assert_eq!(
        out.sbgp,
        [
            runs(FourCC::PASR, &[(1, 1), (2, 2), (1, 1), (1, 0)]),
            runs(FourCC::CASG, &[(1, 0), (3, 1), (1, 0)]),
        ]
    );
}

pub(super) fn essential_group() -> SampleGroupDescriptionBox {
    let mut group = SampleGroupDescriptionBox::decode_exact(
        &b"\x03\0\0\0esgh\0\0\0\x08\0\0\0\x01\0\0\0\x01\0\0\0\x01stsd"[..],
    )
    .unwrap();
    group.default_sample_description_index = Some(0x10001);
    group
}

#[test]
fn a_late_essential_group_cannot_turn_a_partial_index_into_a_complete_export() {
    let mut wire = init(0);
    fragment(&mut wire, 1, |_| {});
    fragment(&mut wire, 2, |traf| {
        traf.sgpd.push(essential_group());
    });
    let s = analyzer_inputs::Inputs::from_bytes("late-essential.mp4", wire.into(), None).unwrap();
    let ids = samples(&s);
    assert_eq!(ids.len(), 2, "{:?}", s.diagnostics);
    let track = s.frame(ids[0]).unwrap().track_id;
    let range = ExportRange {
        start_frame: ids[0].0 as usize,
        end_frame: ids[1].0 as usize,
        snap_to_gop_idr: false,
    };
    for plan in [
        s.export_plan(range),
        s.export_plan(range.av2_annex_b(track)),
    ] {
        let error = plan.unwrap_err().to_string();
        assert!(error.contains("esgh"), "{error}");
    }
}

#[test]
fn missing_media_preserves_the_fragment_mapping_fault_without_inventing_a_frame() {
    let mut wire = init(0);
    fragment(&mut wire, 1, |traf| {
        traf.sgpd.push(description(FourCC::SAP, 0));
        traf.sbgp.push(sap_map(1, &[(2, 0x10002)]));
    });
    wire.truncate(wire.len() - (8 + 2 * GRAY[24..].len()));
    let s = analyzer_inputs::Inputs::from_bytes("sap.mp4", wire.into(), None).unwrap();
    assert!(s.diagnostics.iter().any(|d| d.code == "MP4_SAMPLE_RANGE"));
    let mut faults = s.diagnostics.iter().filter(|d| d.code == "MP4_AV2_SAP");
    let fault = faults.next().unwrap();
    assert_eq!(fault.frame_id, None);
    assert!(fault.detail.contains("index out of range"));
    assert!(faults.next().is_none());
}

#[test]
fn sap_lookup_follows_original_fragment_runs_and_stops_at_the_traf_boundary() {
    let mut wire = init(0);
    fragment(&mut wire, 1, |traf| {
        traf.sgpd.push(description(FourCC::SAP, 0));
        traf.sbgp.push(sap_map(1, &[(1, 0x10001), (1, 0x10002)]));
    });
    fragment(&mut wire, 2, |traf| {
        // X0/M1 is absent, including in the second, unassigned sample.
        traf.sgpd.push(description(FourCC::SAP, 0));
        traf.sbgp.push(sap_map(0x11, &[(1, 0x10001), (1, 0)]));
    });
    fragment(&mut wire, 3, |_| {});
    let s = analyzer_inputs::Inputs::from_bytes("sap.mp4", wire.into(), None).unwrap();
    let ids = samples(&s);
    assert_eq!(ids.len(), 6, "{:?}", s.diagnostics);
    let issues = s
        .diagnostics
        .iter()
        .filter(|d| d.code == "MP4_AV2_SAP")
        .collect::<Vec<_>>();
    assert_eq!(
        issues.iter().map(|d| d.frame_id).collect::<Vec<_>>(),
        [Some(ids[1]), Some(ids[2]), Some(ids[3])],
        "{:?}",
        s.diagnostics
    );
    assert!(issues[0].detail.contains("index out of range"));
    assert!(issues[1].detail.contains("target layer"));
    for (n, id) in ids.into_iter().enumerate() {
        assert_eq!(
            s.mp4_record(id).unwrap().status == Mp4DescriptionStatus::Invalid,
            (1..=3).contains(&n)
        );
        assert!(!s.frame(id).unwrap().is_corrupted);
    }
}

#[test]
fn fragment_overrides_span_truns_and_never_leak_to_the_next_fragment_or_init() {
    let mut wire = init(1);
    fragment(&mut wire, 1, |traf| {
        traf.sgpd.push(description(FourCC::PASR, 0x10000));
    });
    fragment(&mut wire, 2, |traf| {
        traf.sgpd.push(description(FourCC::PASR, 0));
        traf.sbgp.push(runs(FourCC::PASR, &[(1, 0), (1, 0x10001)]));
    });
    fragment(&mut wire, 3, |_| {});
    fragment(&mut wire, 4, |traf| {
        traf.sgpd.push(description(FourCC::PASR, 0x10001));
        traf.sbgp.push(compact(b"\0\0\0\x80pasr\0\0\0\x01\x22\x90"));
    });
    wire.extend(init(0));
    fragment(&mut wire, 1, |_| {});
    let s = analyzer_inputs::Inputs::from_bytes("groups.mp4", wire.into(), None).unwrap();
    let ids = samples(&s);
    assert_eq!(ids.len(), 10, "{:?}", s.diagnostics);
    for (i, id) in ids.into_iter().enumerate() {
        check_selection(
            &s,
            id,
            id,
            (3..=6).contains(&i).then_some((id, FourCC::PASR)),
        );
    }
}
