//! H.274 §8.27.2 and H.266 D.12.10.
use super::{buffering::Readers, *};
use codec_h26x::{VvcShutterDuration, VvcShutterInterval};

// VTM 24.0 random access GOP 32. POCs 0, 2, 1 at TemporalId 0, 4, 5.
const STREAM: &[u8] = include_bytes!("../../../../tests/vtm-shutter-timing.vvc");
const FIXED: &[u8] = &[205, 9, 0, 0, 3, 0xe8, 0x80, 0, 0, 0x32, 0x40];
const TWO: &[u8] = &[205, 13, 0, 0, 3, 0xe8, 0x10, 0, 0, 1, 0x90, 0, 0, 3, 0x28];

#[test]
fn variable_sii_matches_the_target_sps_not_the_number_of_decoded_sublayers() {
    let mut units = first(STREAM, 8);
    let mut readers = Readers::default();
    readers.picture(&units, None);
    units[2] = prefix(0, TWO.to_vec());
    readers.picture(&units, Some(2));
    units[2] = prefix(0, FIXED.to_vec());
    readers.picture(&units, None);
}

#[test]
fn an_sii_cannot_first_appear_after_the_clvs_start() {
    let mut units = vtm();
    let mut readers = Readers::default();
    readers.picture(&units[..7], None);
    units.insert(8, prefix(0, FIXED.to_vec()));
    readers.picture(&units[7..11], Some(1));
}

#[test]
fn vtm_shutter_table_is_indexed_by_picture_tid_even_after_temporal_extraction() {
    let units = first(STREAM, 12);
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut split = VvcAccessUnitSplitter::default();
    let mut groups = Vec::new();
    for (i, nal) in units.into_iter().enumerate() {
        groups.extend(split.push(nal, i).unwrap());
    }
    groups.extend(split.finish().unwrap());
    assert_eq!(groups.len(), 3);
    let base = VvcLayerId::BASE;
    let expected = groups[0].shutter_interval(base).unwrap();
    assert_eq!(expected.sii_time_scale, 27_000_000);
    let VvcShutterDuration::SubLayers(layers) = expected.duration else {
        panic!()
    };
    assert_eq!(
        layers.as_slice(),
        [562_500, 500_000, 450_000, 400_000, 375_000, 300_000]
    );
    assert_eq!(expected.ticks(6), None);
    for (highest, pictures) in [(0, 1), (4, 2), (5, 3)] {
        let point = VvcOperatingPoint::try_new(0, highest).unwrap();
        let plan = survey.select(&groups[0], Some(point), None).unwrap();
        let mut reader = plan.assembler().unwrap();
        let mut actual = Vec::new();
        for (i, group) in groups.iter().enumerate() {
            assert_eq!(group.shutter_interval(base), Some(expected));
            assert_eq!(
                group.shutter_interval_update(base),
                (i == 0).then_some((2, 2))
            );
            assert_eq!(
                group.shutter_interval_source(base),
                group.shutter_interval_update(base)
            );
            let units = plan.extract_au(group.units().to_vec()).unwrap();
            if units.is_empty() {
                continue;
            }
            for (n, source) in units {
                assert!(reader.push(n, source).unwrap().is_none());
            }
            let au = reader.finish_access_unit().unwrap().unwrap();
            assert_eq!(au.shutter_interval(), Some(expected));
            assert_eq!(au.shutter_interval_update(), (i == 0).then_some((2, 2)));
            assert_eq!(au.shutter_interval_source(), au.shutter_interval_update());
            actual.push((au.temporal_id(), expected.ticks(au.temporal_id()).unwrap()));
        }
        assert_eq!(
            actual,
            [(0, 562_500), (4, 375_000), (5, 300_000)][..pictures]
        );
    }
}

#[test]
fn delayed_gdr_is_a_first_picture_but_cold_p_with_external_sets_is_not_proof() {
    let mut units = first(include_bytes!("../../../../tests/vtm-gdr-p.vvc"), 8);
    units.insert(7, prefix(0, FIXED.to_vec()));
    let mut readers = Readers::default();
    readers.picture(&units[..6], None);
    readers.picture(&units[6..], Some(1));
    let mut cold = VvcAccessUnitAssembler::try_with_parameter_sets(&units[1..5]).unwrap();
    for n in &units[6..] {
        assert!(cold.push(n.clone(), ()).unwrap().is_none());
    }
    let au = cold.finish().unwrap().unwrap();
    assert_eq!(au.shutter_interval_update(), Some((1, 2)));
    assert_eq!(au.shutter_interval().unwrap().ticks(0), Some(100));
}

#[test]
fn grouped_layers_keep_independent_intervals_and_local_sources() {
    let mut units = first(GROUPED, 18);
    let mut zero = FIXED.to_vec();
    zero[9] = 0;
    units.insert(16, prefix(1, zero.clone()));
    units.insert(11, prefix(1, zero));
    units.insert(6, prefix(0, FIXED.to_vec()));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut split = VvcAccessUnitSplitter::default();
    let mut groups = Vec::new();
    for (i, n) in units.into_iter().enumerate() {
        groups.extend(split.push(n, i).unwrap());
    }
    groups.extend(split.finish().unwrap());
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&groups[0], None, None).unwrap() else {
        panic!()
    };
    let mut reader = plan.assembler().unwrap();
    for (i, group) in groups.into_iter().enumerate() {
        for (n, tag) in plan.extract_au(group).unwrap() {
            assert!(reader.push(n, tag).unwrap().is_none());
        }
        let au = reader.finish_access_unit().unwrap().unwrap();
        for pu in au.pictures() {
            let layer = pu.layer_id();
            let upper = layer != VvcLayerId::BASE;
            let info = VvcShutterInterval {
                sii_time_scale: 1000,
                duration: VvcShutterDuration::Fixed(if upper { 0 } else { 100 }),
            };
            assert_eq!(pu.shutter_interval(), Some(info));
            assert_eq!(au.shutter_interval(layer), Some(info));
            assert_eq!(
                pu.shutter_interval_update(),
                au.shutter_interval_update(layer)
            );
            assert_eq!(
                pu.shutter_interval_source(),
                au.shutter_interval_source(layer)
            );
            assert_eq!(pu.shutter_interval_update().is_some(), i == 0 || upper);
        }
    }
}

#[test]
fn subpicture_shutter_agreement_preserves_extension_bits_and_the_whole_source() {
    let stream = first(include_bytes!("../../../../tests/vtm-subpic-id31.vvc"), 10);
    let mut idr = stream[..6].to_vec();
    idr.insert(2, prefix(0, FIXED.to_vec()));
    let mut readers = Readers::default();
    readers.picture(&idr, None);
    let mut reader = VvcAccessUnitAssembler::default();
    for n in &idr {
        reader.push(n.clone(), ()).unwrap();
    }
    let first = reader.finish_access_unit().unwrap().unwrap();
    let mut body = [42, 1, 0x59].repeat(4096);
    body.extend([133, 13, 0x5a, 0xe0]);
    body.extend(FIXED);
    let mut second = stream[6..].to_vec();
    second.insert(0, prefix(0, body.clone()));
    readers.picture(&second, None);
    for n in &second {
        reader.push(n.clone(), ()).unwrap();
    }
    let next = reader.finish_access_unit().unwrap().unwrap();
    assert_eq!(first.shutter_interval(), next.shutter_interval());
    assert_eq!(next.shutter_interval_update(), None);
    assert_eq!(next.shutter_interval_source(), Some((0, 4096 * 3 + 6)));
    // Same 65 syntax bits, but a different extension bit and stop bit.
    *body.last_mut().unwrap() = 0x20;
    second[0] = prefix(0, body);
    readers.picture(&idr, None);
    readers.picture(&second, Some(0));
    readers.picture(&idr, None);
}
