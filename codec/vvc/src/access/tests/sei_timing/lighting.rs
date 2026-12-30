//! H.274 §§8.9.2, 8.10.2 and 8.13.2 apply in the layer's own CLVS.
use super::{buffering::Readers, sei_declarations::nested, transfer::push, *};

// VTM 24.0, same three POCs and SII/SPTI as vtm-shutter-timing.vvc.
// --SEIMasteringDisplayColourVolume=1 --SEIMasteringDisplayMaxLuminance=10000000
// --SEIMasteringDisplayPrimaries=13250,34500,7500,3000,34000,16000 --SEIMasteringDisplayWhitePoint=15635,16450
// --SEIMasteringDisplayMinLuminance=1 --SEICLLEnabled=1 --SEICLLMaxContentLightLevel=1000
// --SEICLLMaxPicAvgLightLevel=400 --SEIAVEEnabled=1. Logical payloads, before EPB insertion.
const TIMING: &[u8] = include_bytes!("../../../../tests/vtm-shutter-timing.vvc");
const MDCV: &[u8] = &[
    137, 24, 0x33, 0xc2, 0x86, 0xc4, 0x1d, 0x4c, 0x0b, 0xb8, 0x84, 0xd0, 0x3e, 0x80, 0x3d, 0x13,
    0x40, 0x42, 0, 0x98, 0x96, 0x80, 0, 0, 0, 1,
];
const CLLI: &[u8] = &[144, 4, 3, 0xe8, 1, 0x90];
const OTHER: &[u8] = &[144, 4, 3, 0xe8, 1, 0x91];
const AVE: &[u8] = &[148, 8, 0, 1, 0x86, 0xa0, 0x3d, 0x13, 0x40, 0x42];
const BASE: VvcLayerId = VvcLayerId::BASE;

pub(super) fn groups(units: Vec<VvcNalUnit>) -> Vec<VvcPhysicalAccessUnit<usize>> {
    let mut split = VvcAccessUnitSplitter::default();
    let mut groups = Vec::new();
    for (i, n) in units.into_iter().enumerate() {
        groups.extend(split.push(n, i).unwrap());
    }
    groups.extend(split.finish().unwrap());
    groups
}

#[test]
fn vtm_light_sources_belong_only_to_the_signalling_au_after_temporal_extraction() {
    let mut stream = first(TIMING, 12);
    stream.splice(2..2, [MDCV, CLLI, AVE].map(|data| prefix(0, data.to_vec())));
    let survey: VvcLayerSurvey = stream.iter().map(VvcNalUnit::header).collect();
    let groups = groups(stream);
    assert_eq!(groups.len(), 3);
    for highest in [0, 4, 5] {
        let point = VvcOperatingPoint::try_new(0, highest).unwrap();
        let plan = survey.select(&groups[0], Some(point), None).unwrap();
        let mut selected = plan.assembler().unwrap();
        for (i, group) in groups.iter().enumerate() {
            let light = group.lighting(BASE);
            assert_eq!(light.starts_clvs, i == 0);
            assert_eq!(
                light.mastering_display.value().unwrap().h274_luminance(),
                (Some(1), Some(10_000_000))
            );
            assert_eq!(
                light.content_light.value().unwrap().upper_bounds(),
                (Some(1000), Some(400))
            );
            assert_eq!(
                light.ambient_viewing.value().unwrap().ambient_illuminance,
                100_000
            );
            assert_eq!(light.mastering_display.update(), (i == 0).then_some((2, 2)));
            assert_eq!(light.content_light.update(), (i == 0).then_some((3, 2)));
            assert_eq!(light.ambient_viewing.update(), (i == 0).then_some((4, 2)));
            assert_eq!(
                light.ambient_viewing.source(),
                light.ambient_viewing.update()
            );
            let units = plan.extract_au(group.units().to_vec()).unwrap();
            assert_eq!(units.is_empty(), [0, 4, 5][i] > highest);
            if units.is_empty() {
                continue;
            }
            for (n, tag) in units {
                assert!(selected.push(n, tag).unwrap().is_none());
            }
            let au = selected.finish_access_unit().unwrap().unwrap();
            assert_eq!(au.lighting(), light);
        }
    }
}

#[test]
fn clvs_first_picture_rules_and_exact_extensions_survive_omitted_details() {
    let frames = vtm();
    for (initial, later, ok) in [
        (None, MDCV, false),
        (None, AVE, false),
        (None, CLLI, true),
        (Some(MDCV), MDCV, true),
        (Some(AVE), AVE, true),
        (Some(CLLI), OTHER, false),
        (Some(CLLI), &[144, 5, 3, 0xe8, 1, 0x90, 0x80], false),
        (
            Some(&[148, 9, 0, 1, 0x86, 0xa0, 0x3d, 0x13, 0x40, 0x42, 0x80][..]),
            AVE,
            false,
        ),
    ] {
        for skip in [0, 4096] {
            let mut readers = Readers::default();
            let mut first = frames[..7].to_vec();
            if let Some(data) = initial {
                first.insert(5, prefix(0, data.to_vec()));
            }
            let mut second = frames[7..10].to_vec();
            let mut raw = [42, 1, 0x55].repeat(skip);
            raw.extend(nested(later));
            second.insert(1, prefix(0, raw));
            readers.picture(&first, None);
            readers.picture(&second, (!ok).then_some(1));
            // A new IDR is independent even after a rejected update.
            readers.picture(&frames[..7], None);
        }
    }
}

#[test]
fn a_cold_inter_picture_does_not_prove_initial_absence() {
    let units = first(include_bytes!("../../../../tests/vtm-gdr-p.vvc"), 10);
    let mut cold = VvcAccessUnitAssembler::try_with_parameter_sets(&units[1..5]).unwrap();
    assert!(!push(&mut cold, &units[6..8]).lighting().starts_clvs);
    let mut later = units[8..].to_vec();
    later.insert(1, prefix(0, [MDCV, CLLI, AVE].concat()));
    let light = push(&mut cold, &later).lighting();
    assert!(!light.starts_clvs);
    assert_eq!(light.mastering_display.update(), Some((1, 2)));
    assert_eq!(light.content_light.update(), Some((1, 28)));
    assert_eq!(light.ambient_viewing.update(), Some((1, 34)));
}

#[test]
fn cra_and_gdr_mark_a_boundary_only_at_start_or_after_eos() {
    use VvcNaluType::{CraNut, EosNut, GdrNut};
    for kind in [CraNut, GdrNut] {
        let mut reader = VvcAccessUnitAssembler::default();
        let mut idr = two_slices();
        idr.insert(2, prefix(0, [MDCV, CLLI, AVE].concat()));
        let first = push(&mut reader, &idr).lighting();
        assert!(first.starts_clvs);
        let mut ending = reader.clone();
        let next = two_slice_refresh(kind);
        let continuation = push(&mut reader, &next).lighting();
        assert!(!continuation.starts_clvs);
        assert_eq!(
            continuation.mastering_display.value(),
            first.mastering_display.value()
        );
        assert_eq!(
            continuation.content_light.value(),
            first.content_light.value()
        );
        assert_eq!(continuation.content_light.source(), None);
        let cold = push(&mut VvcAccessUnitAssembler::default(), &next).lighting();
        assert!(cold.starts_clvs);
        assert_eq!(cold.content_light.value(), None);
        let mut last = next.clone();
        last.push(nal(EosNut, &[]));
        assert_eq!(push(&mut ending, &last).lighting(), continuation);
        assert_eq!(push(&mut ending, &next).lighting(), cold);
    }
}

#[test]
fn late_content_light_is_a_clvs_bound_with_only_local_evidence() {
    let frames = vtm();
    let mut reader = VvcAccessUnitAssembler::default();
    let initial = push(&mut reader, &frames[..7]);
    let mut later = frames[7..10].to_vec();
    later.insert(1, prefix(0, CLLI.to_vec()));
    let evidence = push(&mut reader, &later).lighting().content_light;
    assert_eq!(evidence.source(), Some((1, 2)));
    let inherited = push(&mut reader, &frames[10..13]).lighting().content_light;
    assert_eq!(inherited.value(), evidence.value());
    assert_eq!(inherited.source(), None);
    assert_eq!(initial.lighting().content_light.value(), None);
    let mut replacement = frames[..7].to_vec();
    replacement.insert(5, prefix(0, OTHER.to_vec()));
    let next = push(&mut reader, &replacement).lighting();
    assert!(next.starts_clvs);
    assert_ne!(next.content_light.value(), inherited.value());
}

#[test]
fn local_subpicture_evidence_is_distinct_from_a_whole_picture_bound() {
    let stream = first(include_bytes!("../../../../tests/vtm-subpic-id31.vvc"), 10);
    let sub = |id, data: &[u8]| prefix(0, [&[133, 8, 0x5a, id][..], data].concat());
    let mut first = stream[..6].to_vec();
    let mut later = stream[6..].to_vec();
    first.insert(2, sub(0xe0, CLLI));
    later.insert(0, sub(0x60, OTHER));
    let mut reader = VvcAccessUnitAssembler::default();
    let partial = push(&mut reader, &first).lighting().content_light;
    assert_eq!(partial.source(), Some((2, 6)));
    assert_eq!(partial.update(), None);
    assert_eq!(partial.value(), None);
    let other = push(&mut reader, &later).lighting().content_light;
    assert_eq!(other.source(), Some((0, 6)));
    assert_eq!(other.value(), None);
    let mut readers = Readers::default();
    readers.picture(&first, None);
    later[0] = sub(0xe0, OTHER);
    readers.picture(&later, Some(0));
    first.insert(3, prefix(0, CLLI.to_vec()));
    let complete = push(&mut reader, &first).lighting().content_light;
    assert_eq!(complete.source(), Some((3, 2)));
    assert_eq!(complete.update(), Some((3, 2)));
    later[0] = sub(0x60, CLLI);
    let repeated = push(&mut reader, &later).lighting().content_light;
    assert_eq!(repeated.source(), Some((0, 6)));
    assert_eq!(repeated.update(), None);
    assert!(complete.value().is_some());
    assert_eq!(repeated.value(), complete.value());
}

#[test]
fn a_promoted_nested_source_has_distinct_rbsp_coordinates() {
    let mut stream = first(SEPARATE, 15);
    stream.insert(7, prefix(0, nested(MDCV)));
    let survey: VvcLayerSurvey = stream.iter().map(VvcNalUnit::header).collect();
    let group = physical(stream).unwrap();
    let original = group.lighting(BASE);
    assert_eq!(original.mastering_display.update(), Some((7, 5)));
    assert!(original.starts_clvs);
    let plan = survey
        .select(
            &group,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut r = plan.assembler().unwrap();
    for (nal, tag) in plan.extract_au(group.units().to_vec()).unwrap() {
        assert!(r.push(nal, tag).unwrap().is_none());
    }
    let au = r.finish_access_unit().unwrap().unwrap();
    let kept = au.lighting();
    assert!(kept.starts_clvs);
    assert_eq!(
        kept.mastering_display.value(),
        original.mastering_display.value()
    );
    let (i, at) = kept.mastering_display.update().unwrap();
    assert_eq!(at, 2);
    assert!(
        matches!(&au.units()[i].1,VvcExtractionSource::Promoted(7,origins) if origins.original_byte(at)==Some(5))
    );
}

#[test]
fn restarting_one_layer_changes_only_its_clvs_and_evidence() {
    // Independent VTM layers. Keep the lower TRAIL at POC 1 but replace
    // upper TRAIL with its IDR, changing only its eight-bit POC LSB.
    let mut stream = first(GROUPED, 18);
    stream[16] = edited(&stream[11], |bytes| bytes[1] = 1);
    stream[17] = stream[12].clone();
    stream.insert(16, prefix(1, OTHER.to_vec()));
    stream.insert(6, prefix(0, nested(CLLI)));
    let survey: VvcLayerSurvey = stream.iter().map(VvcNalUnit::header).collect();
    let groups = groups(stream);
    assert_eq!(groups.len(), 2);
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&groups[0], None, None).unwrap() else {
        panic!()
    };
    let mut reader = plan.assembler().unwrap();
    let upper = VvcLayerId::try_from(1).unwrap();
    for (i, group) in groups.into_iter().enumerate() {
        let original = [group.lighting(BASE), group.lighting(upper)];
        assert_eq!(original[0].starts_clvs, i == 0);
        assert!(original[1].starts_clvs);
        assert_eq!(
            original[0].content_light.update(),
            (i == 0).then_some((6, 5))
        );
        assert_eq!(
            original[1].content_light.update(),
            Some(if i == 0 { (6, 5) } else { (3, 2) })
        );
        for (n, tag) in plan.extract_au(group).unwrap() {
            assert!(reader.push(n, tag).unwrap().is_none());
        }
        let au = reader.finish_access_unit().unwrap().unwrap();
        for pu in au.pictures() {
            let layer = pu.layer_id();
            let light = pu.lighting();
            assert_eq!(light, au.lighting(layer));
            assert_eq!(light.starts_clvs, pu.starts_clvs());
            let value = light.content_light.value().unwrap();
            assert_eq!(
                Some(value),
                original[usize::from(layer.get())].content_light.value()
            );
            assert_eq!(
                value.max_pic_average_light_level,
                if i == 1 && layer == upper { 401 } else { 400 }
            );
            if let Some((index, _)) = light.content_light.source() {
                assert_eq!(
                    au.units()[index].0.header().nuh_layer_id,
                    if i == 0 { BASE } else { upper }
                );
            }
        }
    }
}

#[test]
fn a_temporally_excluded_clli_does_not_create_selected_history() {
    let mut stream = first(TIMING, 12);
    let mut h = VvcNaluHeader::new(VvcNaluType::PrefixSeiNut);
    h.nuh_temporal_id_plus1 = stream[8].header().nuh_temporal_id_plus1;
    stream.insert(
        8,
        VvcNalUnit::try_new(h, prefix(0, CLLI.to_vec()).payload().clone()).unwrap(),
    );
    let survey: VvcLayerSurvey = stream.iter().map(VvcNalUnit::header).collect();
    let groups = groups(stream);
    assert_eq!(
        groups[1].lighting(BASE).content_light.update(),
        Some((0, 2))
    );
    assert!(groups[2].lighting(BASE).content_light.value().is_some());
    for highest in [0, 4] {
        let point = VvcOperatingPoint::try_new(0, highest).unwrap();
        let plan = survey.select(&groups[0], Some(point), None).unwrap();
        let mut selected = plan.assembler().unwrap();
        let mut updates = Vec::new();
        for group in &groups {
            for (n, tag) in plan.extract_au(group.units().to_vec()).unwrap() {
                assert!(selected.push(n, tag).unwrap().is_none());
            }
            if let Some(au) = selected.finish_access_unit().unwrap() {
                updates.push(au.lighting().content_light.update());
            }
        }
        assert_eq!(
            updates,
            [None, Some((0, 2))][..if highest == 0 { 1 } else { 2 }]
        );
    }
}

#[test]
fn retained_layer_history_does_not_describe_an_absent_picture() {
    let mut stream = first(GROUPED, 18);
    stream.drain(14..16); // AU 1 carries only layer 1
    stream.insert(6, prefix(0, nested(CLLI)));
    let groups = groups(stream);
    let upper = VvcLayerId::try_from(1).unwrap();
    assert!(groups[0].lighting(BASE).content_light.value().is_some());
    let absent = groups[1].lighting(BASE);
    assert_eq!(absent.content_light.value(), None);
    assert!(!absent.starts_clvs);
    let other = groups[1].lighting(upper);
    assert_eq!(
        other
            .content_light
            .value()
            .unwrap()
            .max_pic_average_light_level,
        400
    );
    assert_eq!(other.content_light.source(), None);
}
