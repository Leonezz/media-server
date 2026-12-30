//! AV2-ISOBMFF §3.3.6 and ISO/IEC 14496-12 §§8.9, 10.6.
//! Keep the physical mapping independently of sync and target validation.

use super::*;
use mp4_adapter::inventory::{
    SampleSapGroup, SampleSapGroups, VisualGroupDefaults, VisualSampleGroups,
};
use mp4_formats::boxes::{
    CompactSampleToGroupBox, SampleGroupDescriptionBox, SampleGroupMapping, SampleToGroupBox,
    SampleToGroupEntry, SapGroupParameter, SapType,
};

pub(super) fn table(kind: Av2SampleEntryKind) -> SampleTableBox {
    let wire = encoded(kind, false, &av2_frames());
    init(&wire).1.tracks.remove(0).mdia.minf.stbl
}

pub(super) fn fragment() -> TrackFragmentBox {
    let wire = encoded(Au02, true, &av2_frames());
    let mut fragments = extract_top_level_boxes(&wire)
        .into_iter()
        .filter(|(kind, _)| *kind == FourCC::MOOF)
        .map(|(_, payload)| {
            MovieFragmentBox::decode_exact(payload)
                .unwrap()
                .trafs
                .remove(0)
        });
    let mut traf = fragments.next().unwrap();
    for next in fragments {
        traf.truns.extend(next.truns);
    }
    assert_eq!(traf.truns.iter().map(|t| t.sample_count).sum::<u32>(), 3);
    traf
}

pub(super) fn descriptions(default: u32) -> SampleGroupDescriptionBox {
    let mut table = SampleGroupDescriptionBox::decode_exact(
        &b"\x02\0\0\0sap \0\0\0\x01\0\0\0\0\0\0\0\x02\x01\x84"[..],
    )
    .unwrap();
    table.default_sample_description_index = Some(default);
    table
}

pub(super) fn runs(parameter: Option<u32>, runs: &[(u32, u32)]) -> SampleGroupMapping {
    SampleGroupMapping::Runs(SampleToGroupBox {
        full_header: FullBoxHeader::new(u8::from(parameter.is_some()), 0),
        grouping_type: FourCC::SAP,
        grouping_type_parameter: parameter,
        entries: runs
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

pub(super) fn compact(raw: &[u8]) -> SampleGroupMapping {
    SampleGroupMapping::Compact(CompactSampleToGroupBox::decode_exact(raw).unwrap())
}

pub(super) fn assignment(parameter: Option<u32>, value: u8) -> SampleSapGroups {
    let mut stbl = table(Au02);
    let mut entries = descriptions(0);
    entries.entries[0].payload = Bytes::copy_from_slice(&[value]);
    stbl.sgpd = vec![entries];
    stbl.sbgp = vec![runs(parameter, &[(1, 1)])];
    row(&mut VisualGroupDefaults::new(&stbl).samples(&stbl))
}

fn row(groups: &mut VisualSampleGroups<'_>) -> SampleSapGroups {
    assert_eq!(groups.next_sample(), None);
    groups.sample_sap().unwrap()
}

fn only(groups: &mut VisualSampleGroups<'_>) -> SampleSapGroup {
    let current = row(groups);
    assert_eq!(current.iter().len(), 1);
    current.iter().next().unwrap().unwrap()
}

fn key(group: SampleSapGroup) -> Option<(bool, u32)> {
    group.description.map(|d| (d.fragment_local, d.index))
}

#[test]
fn a_temporal_filter_can_hide_all_frames_without_deleting_the_operating_point() {
    // Three local points in OPS 1. Only point 1 includes T3.
    let ops = Av2Obu::decode_exact(
        &[
            0x0e, 0x48, 0x0b, 0, 0, 2, 0, 0x44, 2, 0, 0x7c, 2, 0, 0x44, 0x40,
        ][..],
    )
    .unwrap();
    let data = include_bytes!("../../../../../codec/av2/tests/data/avm-leading-t3.obu");
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(2000, &[ops]).unwrap();
    let mut stbl = table(Au02);
    stbl.sgpd = vec![descriptions(0)];
    stbl.sbgp = [0x82, 0x92, 0xa2]
        .map(|id| runs(Some(id), &[(3, 0)]))
        .into();
    let mut groups = VisualGroupDefaults::new(&stbl).samples(&stbl);
    for (start, end, mask) in [(2, 77, 7), (79, 208, 7), (210, 255, 2)] {
        let sample = Av2ObuStream::decode_exact(&data[start..end]).unwrap();
        let unit = a.assemble_external_unit(start, sample.obus).unwrap();
        let scope = a.operating_point_scope(&unit).unwrap();
        assert_eq!(scope.point_count(0, 1), 3);
        assert_eq!(scope.point_mask(0, 1), mask);
        row(&mut groups).validate_av2(Some(&scope)).unwrap();
    }
}

#[test]
fn flat_mappings_keep_zero_targets_and_reorder_without_the_source_tables() {
    for kind in [Av02, Au02] {
        let saved = {
            let mut stbl = table(kind);
            let mut other = descriptions(0);
            other.grouping_type = FourCC::ILCE;
            stbl.sgpd = vec![other, descriptions(1)];
            let mut visual = runs(None, &[(1, 0), (1, 1)]);
            let SampleGroupMapping::Runs(v) = &mut visual else {
                unreachable!()
            };
            v.grouping_type = FourCC::ILCE;
            stbl.sbgp = vec![
                visual,
                runs(Some(1), &[(0, 2), (1, 0), (1, 2)]),
                compact(b"\0\0\0\x40sap \0\0\0\x02\0\0\0\x01\x22\x20"),
            ];
            let parsed = SampleTableBox::decode_exact(stbl.encode_to_bytes().unwrap()).unwrap();
            assert_eq!(parsed.stss, stbl.stss);
            let mut groups = VisualGroupDefaults::new(&parsed).samples(&parsed);
            assert_eq!(groups.sap_error(), None);
            assert!(groups.sample_sap().is_none());
            let first = row(&mut groups);
            assert_eq!(
                groups.next_sample().unwrap().unsupported,
                Some(FourCC::ILCE)
            );
            let second = groups.sample_sap().unwrap();
            let third = row(&mut groups);
            groups.next_sample();
            assert!(groups.sample_sap().is_none());
            [third, first, second]
        };
        for (sample, indices) in saved.into_iter().zip([[1, 1], [0, 2], [2, 0]]) {
            assert_eq!(sample.iter().len(), 2);
            for (slot, (group, index)) in sample.iter().zip(indices).enumerate() {
                let group = group.unwrap();
                assert_eq!(
                    group.mapping,
                    Some(([FourCC::SBGP, FourCC::CSGP][slot], slot + 1))
                );
                assert_eq!(
                    group.parameter,
                    Some(SapGroupParameter::from((slot + 1) as u32))
                );
                assert_eq!(key(group), (index != 0).then_some((false, index)));
                if let Some(d) = group.description {
                    assert_eq!(d.entry.dependent_flag, index == 2);
                    assert_eq!(
                        d.entry.sap_type,
                        if index == 2 {
                            SapType::Type4
                        } else {
                            SapType::Type1
                        }
                    );
                }
            }
        }
    }
}

#[test]
fn traf_default_override_and_cancellation_do_not_change_the_next_fragment() {
    let mut stbl = table(Av02);
    stbl.sgpd = vec![descriptions(2)];
    let defaults = VisualGroupDefaults::new(&stbl);
    let mut traf = fragment();
    for (local, expected) in [
        (Some(0x10001), Some((true, 1))),
        (Some(0x10000), None),
        (Some(1), Some((false, 1))),
        (Some(0), None),
        (None, Some((false, 2))),
    ] {
        traf.sgpd = local.map(descriptions).into_iter().collect();
        let mut groups = defaults.fragment(&traf);
        assert_eq!(groups.sap_error(), None);
        for _ in 0..3 {
            if expected.is_some() {
                let group = only(&mut groups);
                assert_eq!((group.mapping, group.parameter), (None, None));
                assert_eq!(key(group), expected);
            } else {
                groups.next_sample();
                assert!(groups.sample_sap().is_none());
            }
        }
    }
    // A v1 local table behaves as a local default of zero (§8.9.3.3).
    let mut v1 = descriptions(0);
    v1.full_header.version = 1;
    v1.default_sample_description_index = None;
    traf.sgpd = vec![v1];
    let mut groups = defaults.fragment(&traf);
    groups.next_sample();
    assert!(groups.sample_sap().is_none());
}

#[test]
fn fragment_run_offsets_and_compact_msb_select_the_actual_table() {
    let mut stbl = table(Au02);
    stbl.sgpd = vec![descriptions(2)];
    let defaults = VisualGroupDefaults::new(&stbl);
    let mut traf = fragment();
    traf.sgpd = vec![descriptions(0x10002)];
    traf.sbgp = vec![
        runs(Some(1), &[(1, 1), (1, 0x10002), (1, 0)]),
        compact(b"\0\0\0\xc0sap \0\0\0\x02\0\0\0\x01\x23\x91"),
        compact(b"\0\0\0\xc0sap \0\0\0\x0f\0\0\0\x01\x22\x28"),
    ];
    let traf = TrackFragmentBox::decode_exact(traf.encode_to_bytes().unwrap()).unwrap();
    let mut groups = defaults.fragment(&traf);
    assert_eq!(groups.sap_error(), None);
    let local = |index| Some((true, index));
    let track = |index| Some((false, index));
    for expected in [
        [track(1), local(1), track(2)],
        [local(2), track(1), None],
        [None, local(1), local(2)],
    ] {
        let current = row(&mut groups);
        let actual = current.iter().map(|g| key(g.unwrap())).collect::<Vec<_>>();
        assert_eq!(actual, expected);
        let last = current.iter().last().unwrap().unwrap();
        assert_eq!(last.parameter.unwrap().layer_id_method_idc(), 15);
        assert!(last.parameter.unwrap().av2_target().unwrap().is_none());
    }
}

#[test]
fn dangling_references_only_affect_their_original_rows_and_mappings() {
    let mut stbl = table(Av02);
    stbl.sgpd = vec![descriptions(1)];
    let defaults = VisualGroupDefaults::new(&stbl);
    let mut traf = fragment();
    traf.sgpd = vec![descriptions(1)];
    traf.sbgp = vec![
        runs(Some(1), &[(1, 0x10000), (1, 1), (1, 0x10003)]),
        compact(b"\0\0\0\xc0sap \0\0\0\x02\0\0\0\x01\x33\x1b\x90"),
    ];
    let mut groups = defaults.fragment(&traf);
    assert_eq!(groups.sap_error(), None);
    for bad in [0, 1, 0] {
        let current = row(&mut groups);
        let bindings = current.iter().collect::<Vec<_>>();
        let error = bindings[bad].unwrap_err();
        assert_eq!(
            (error.box_type, error.index),
            ([FourCC::SBGP, FourCC::CSGP][bad], bad)
        );
        assert_eq!(key(bindings[1 - bad].unwrap()).unwrap().1, 1);
    }
    traf.sbgp = vec![runs(None, &[(3, 0x10001)])];
    traf.sgpd.clear();
    let mut groups = defaults.fragment(&traf);
    assert!(row(&mut groups).iter().next().unwrap().is_err());
}

#[track_caller]
fn error_at(groups: &VisualSampleGroups<'_>, kind: FourCC, index: usize) {
    let error = groups.sap_error().unwrap();
    assert_eq!((error.box_type, error.index), (kind, index));
}

#[test]
fn parameter_identity_is_shared_by_both_box_kinds_and_ignores_method_zero_reserved_bits() {
    let mut stbl = table(Au02);
    stbl.sgpd = vec![descriptions(0)];
    let defaults = VisualGroupDefaults::new(&stbl);
    let untyped = compact(b"\0\0\0\0sap \0\0\0\0");
    let all = compact(b"\0\0\0\x40sap \0\0\0\0\0\0\0\0");
    let layer = compact(b"\0\0\0\x40sap \0\0\0\x01\0\0\0\0");
    for (a, b, kind, index) in [
        (runs(None, &[]), layer.clone(), FourCC::SBGP, 0),
        (runs(Some(1), &[]), untyped.clone(), FourCC::CSGP, 1),
        (layer, runs(Some(1), &[]), FourCC::SBGP, 1),
        (runs(Some(0x1234_5670), &[]), all, FourCC::CSGP, 1),
    ] {
        stbl.sbgp = vec![a, b];
        error_at(&defaults.samples(&stbl), kind, index);
    }
    stbl.sbgp = vec![untyped];
    let mut groups = defaults.samples(&stbl);
    let current = only(&mut groups);
    assert_eq!(current.mapping, Some((FourCC::CSGP, 0)));
    assert_eq!((current.parameter, current.description), (None, None));

    stbl.sbgp = vec![runs(Some(0x1234_5670), &[]), runs(Some(0x81), &[(3, 0)])];
    let mut groups = defaults.samples(&stbl);
    assert_eq!(groups.sap_error(), None);
    let current = row(&mut groups);
    let bound = current.iter().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(u32::from(bound[0].parameter.unwrap()), 0x1234_5670);
    assert!(bound[1].parameter.unwrap().av2_target().is_err());
    assert!(bound.iter().all(|v| v.description.is_none()));
}

#[test]
fn invalid_tables_and_static_flags_are_detected_even_on_empty_initializations() {
    let mut stbl = table(Av02);
    stbl.stsz.mode = SampleSizeMode::Variable(vec![]);
    #[track_caller]
    fn check(stbl: &SampleTableBox, kind: FourCC, index: usize) {
        let mut groups = VisualGroupDefaults::new(stbl).samples(stbl);
        error_at(&groups, kind, index);
        assert!(groups.sample_sap().is_none());
        groups.next_sample();
        assert!(groups.sample_sap().is_none());
    }
    stbl.sgpd = vec![descriptions(1), descriptions(1)];
    check(&stbl, FourCC::SGPD, 1);
    for invalid in [3, 0x10000, 0x10001] {
        stbl.sgpd = vec![descriptions(invalid)];
        check(&stbl, FourCC::SGPD, 0);
    }
    stbl.sgpd[0].entries[0].payload = Bytes::new();
    stbl.sgpd[0].default_sample_description_index = Some(0);
    check(&stbl, FourCC::SGPD, 0);

    stbl.sbgp = vec![runs(None, &[])];
    stbl.sgpd.clear();
    check(&stbl, FourCC::SBGP, 0);
    stbl.sgpd = vec![descriptions(1)];
    stbl.sgpd[0].full_header.flags = 2;
    check(&stbl, FourCC::SBGP, 0);
    stbl.sgpd[0].full_header.flags = 0;
    stbl.sbgp = vec![runs(None, &[(1, 1)])];
    check(&stbl, FourCC::SBGP, 0);
    stbl.sbgp = vec![runs(None, &[(0, 3)])];
    check(&stbl, FourCC::SBGP, 0);
    stbl.sbgp = vec![compact(b"\0\0\0\x80sap \0\0\0\0")];
    check(&stbl, FourCC::CSGP, 0);
}

#[test]
fn fragment_declarations_and_run_coverage_are_checked_against_the_whole_traf() {
    let mut stbl = table(Av02);
    stbl.sgpd = vec![descriptions(0)];
    let mut traf = fragment();
    traf.sgpd = vec![descriptions(0x10001)];
    stbl.sgpd[0].full_header.flags = 1;
    error_at(
        &VisualGroupDefaults::new(&stbl).fragment(&traf),
        FourCC::SGPD,
        0,
    );
    stbl.sgpd[0].full_header.flags = 2;
    let defaults = VisualGroupDefaults::new(&stbl);
    assert_eq!(key(only(&mut defaults.fragment(&traf))), Some((true, 1)));
    traf.sbgp = vec![runs(None, &[(3, 0)])];
    error_at(&defaults.fragment(&traf), FourCC::SBGP, 0);
    stbl.sgpd[0].full_header.flags = 0;
    let defaults = VisualGroupDefaults::new(&stbl);
    for bad in [3, 0x10003] {
        traf.sgpd = vec![descriptions(bad)];
        error_at(&defaults.fragment(&traf), FourCC::SGPD, 0);
    }
    traf.sgpd.clear();
    for count in [0, 2, 4] {
        traf.sbgp = vec![runs(None, &[(count, 0)])];
        error_at(&defaults.fragment(&traf), FourCC::SBGP, 0);
    }
    traf.sbgp = vec![compact(b"\0\0\0\0sap \0\0\0\x01\x14\x10")];
    error_at(&defaults.fragment(&traf), FourCC::CSGP, 0);
    let SampleGroupMapping::Compact(c) = &mut traf.sbgp[0] else {
        unreachable!()
    };
    c.patterns[0].sample_count = 3;
    c.indices.clear();
    error_at(&defaults.fragment(&traf), FourCC::CSGP, 0);
    traf.sgpd = vec![descriptions(1), descriptions(1)];
    error_at(&defaults.fragment(&traf), FourCC::SGPD, 1);
}

#[test]
fn sap_visits_share_the_visual_limit_without_allocating_for_repetitions() {
    let mut stbl = table(Au02);
    let mut other = descriptions(1);
    other.grouping_type = FourCC::ILCE;
    stbl.sgpd = vec![other, descriptions(1)];
    let defaults = VisualGroupDefaults::new(&stbl);
    // Exactly half of the visit budget is already used by the ILCE default.
    let count = 32 * 1024 * 1024;
    stbl.stsz.mode = SampleSizeMode::Uniform {
        sample_size: NonZeroU32::MIN,
        sample_count: count,
    };
    stbl.sbgp = vec![runs(Some(1), &[(count, 2)])];
    let mut groups = defaults.samples(&stbl);
    assert_eq!(groups.sap_error(), None);
    assert_eq!(
        groups.next_sample().unwrap().unsupported,
        Some(FourCC::ILCE)
    );
    assert_eq!(
        key(groups.sample_sap().unwrap().iter().next().unwrap().unwrap()),
        Some((false, 2))
    );
    stbl.sbgp.push(runs(Some(2), &[(count, 0)]));
    let groups = defaults.samples(&stbl);
    error_at(&groups, FourCC::SBGP, 1);
    assert!(groups.sap_error().unwrap().reason.contains("budget"));

    // No codec-specific admission or accounting for a non-AV2 track.
    stbl.stsd.entries = vec![SampleEntry::Avc {
        kind: AvcSampleEntryKind::Avc1,
        visual: VisualSampleEntryHeader::new(640, 360),
        avcc: avcc_bytes(),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    }];
    let mut groups = VisualGroupDefaults::new(&stbl).samples(&stbl);
    assert_eq!(groups.sap_error(), None);
    assert_eq!(
        groups.next_sample().unwrap().unsupported,
        Some(FourCC::ILCE)
    );
    assert!(groups.sample_sap().is_none());
}

#[test]
fn partial_compact_cycles_keep_the_next_pattern_and_unmapped_tail_aligned() {
    let raw = mp4_formats::boxes::Av2SourceEntry::decode_exact(remux::source(Av02, false)).unwrap();
    let mut stbl = empty_stbl(SampleEntry::PreservedAv2(raw.into()));
    stbl.stsz.mode = SampleSizeMode::Uniform {
        sample_size: NonZeroU32::MIN,
        sample_count: 9,
    };
    stbl.sgpd = vec![descriptions(1)];
    // [2,0] for five samples, [0,1,2] for three, then the default.
    stbl.sbgp = vec![compact(b"\0\0\0\0sap \0\0\0\x02\x25\x33\x20\x01\x20")];
    let mut groups = VisualGroupDefaults::new(&stbl).samples(&stbl);
    let held = (0..9).map(|_| row(&mut groups)).collect::<Vec<_>>();
    for (value, entry) in held.iter().zip([2, 0, 2, 0, 2, 0, 1, 2, 1]).rev() {
        let item = value.iter().next().unwrap().unwrap();
        assert_eq!(
            (item.parameter, item.mapping),
            (None, Some((FourCC::CSGP, 0)))
        );
        assert_eq!(key(item), (entry != 0).then_some((false, entry)));
    }
}

#[test]
fn fragment_local_namespace_requires_fewer_than_65536_track_descriptions() {
    let mut stbl = table(Au02);
    let mut track = descriptions(0);
    track.entries.resize(65535, track.entries[0].clone());
    stbl.sgpd = vec![track];
    let mut traf = fragment();
    traf.sgpd = vec![descriptions(0x10001)];
    traf.sbgp = vec![runs(None, &[(1, 65535), (2, 0x10001)])];
    let defaults = VisualGroupDefaults::new(&stbl);
    let mut groups = defaults.fragment(&traf);
    assert_eq!(key(only(&mut groups)), Some((false, 65535)));
    assert_eq!(key(only(&mut groups)), Some((true, 1)));

    let track = &mut stbl.sgpd[0];
    track.entries.push(track.entries[0].clone());
    let defaults = VisualGroupDefaults::new(&stbl);
    error_at(&defaults.fragment(&traf), FourCC::SGPD, 0);
    // No local namespace in a flat table. The explicit sample index still
    // has 32 bits, despite the narrower range of the default index.
    stbl.sbgp = vec![runs(None, &[(3, 65536)])];
    assert_eq!(
        key(only(&mut defaults.samples(&stbl))),
        Some((false, 65536))
    );
}
