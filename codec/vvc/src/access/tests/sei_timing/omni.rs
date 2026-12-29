use super::{buffering::Readers, lighting::groups, sei_declarations::nested, transfer::push, *};
const BASE: VvcLayerId = VvcLayerId::BASE;
const TIMING: &[u8] = include_bytes!("../../../../tests/vtm-shutter-timing.vvc");
// VTM 24.0 SEI messages, before emulation prevention.
const ERP: &[u8] = &[150, 3, 0x61, 2, 4];
const FLAT: &[u8] = &[150, 1, 0x44];
const CUBE: &[u8] = &[153, 5, 0x51, 0x40, 0x41, 0x84, 0x42];
const HEMI: &[u8] = &[
    153, 16, 0x64, 0x87, 0xf3, 0xe7, 0x3f, 0x1f, 0x81, 0xfc, 0xfa, 0x4f, 0xc7, 0xf4, 0x7f, 0x3e,
    0x98, 0xc0,
];

#[test]
fn the_initial_projection_kind_is_stable_even_across_cancellation_and_omission() {
    let frames = vtm();
    for (initial, later, ok) in [
        (None, ERP, false),
        (None, &[153, 1, 0xc0][..], false),
        (Some(ERP), FLAT, true),
        (Some(ERP), &[150, 1, 0xc0], true),
        (Some(ERP), CUBE, false),
        (Some(CUBE), HEMI, true),
        (Some(&[153, 1, 0xc0]), FLAT, false),
    ] {
        for omit in [0, 4096] {
            let mut readers = Readers::default();
            let mut idr = frames[..7].to_vec();
            if let Some(message) = initial {
                idr.insert(5, prefix(0, message.to_vec()));
            }
            readers.picture(&idr, None);
            let mut p = frames[7..10].to_vec();
            let mut raw = [42, 1, 0x55].repeat(omit);
            raw.extend(nested(later));
            p.insert(1, prefix(0, raw));
            readers.picture(&p, (!ok).then_some(1));
            readers.picture(&idr, None);
        }
    }
}

#[test]
fn a_cold_inter_picture_does_not_prove_no_initial_projection() {
    let units = first(include_bytes!("../../../../tests/vtm-gdr-p.vvc"), 10);
    let mut cold = VvcAccessUnitAssembler::try_with_parameter_sets(&units[1..5]).unwrap();
    assert!(!push(&mut cold, &units[6..8]).lighting().starts_clvs);
    let mut later = units[8..].to_vec();
    later.insert(1, prefix(0, CUBE.to_vec()));
    assert_eq!(
        push(&mut cold, &later)
            .omnidirectional()
            .generalized_cubemap_projection,
        Some((1, 2))
    );
}

#[test]
fn projection_is_scoped_to_actual_layers_and_promoted_rbsp_offsets() {
    let mut stream = first(SEPARATE, 15);
    stream.insert(7, prefix(0, nested(CUBE)));
    let survey: VvcLayerSurvey = stream.iter().map(VvcNalUnit::header).collect();
    let group = physical(stream).unwrap();
    assert_eq!(
        group.omnidirectional(BASE).generalized_cubemap_projection,
        Some((7, 5))
    );
    let plan = survey
        .select(
            &group,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut r = plan.assembler().unwrap();
    for (n, tag) in plan.extract_au(group.units().to_vec()).unwrap() {
        assert!(r.push(n, tag).unwrap().is_none());
    }
    let au = r.finish_access_unit().unwrap().unwrap();
    let (i, at) = au.omnidirectional().generalized_cubemap_projection.unwrap();
    assert_eq!(at, 2);
    assert!(
        matches!(&au.units()[i].1,VvcExtractionSource::Promoted(7,origins) if origins.original_byte(at)==Some(5))
    );
}

#[test]
fn a_new_clvs_can_change_projection_in_only_one_layer() {
    let mut stream = first(GROUPED, 18);
    stream[16] = edited(&stream[11], |bytes| bytes[1] = 1);
    stream[17] = stream[12].clone();
    stream.insert(16, prefix(1, CUBE.to_vec()));
    stream.insert(6, prefix(0, nested(ERP)));
    let survey: VvcLayerSurvey = stream.iter().map(VvcNalUnit::header).collect();
    let all = groups(stream);
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&all[0], None, None).unwrap() else {
        panic!()
    };
    let mut reader = plan.assembler().unwrap();
    let upper = VvcLayerId::try_from(1).unwrap();
    for (i, group) in all.into_iter().enumerate() {
        let first = group.omnidirectional(BASE);
        let second = group.omnidirectional(upper);
        assert_eq!(first.equirectangular_projection, (i == 0).then_some((6, 5)));
        assert_eq!(first.generalized_cubemap_projection, None);
        assert_eq!(
            second.equirectangular_projection,
            first.equirectangular_projection
        );
        assert_eq!(
            second.generalized_cubemap_projection,
            (i == 1).then_some((3, 2))
        );
        for (n, tag) in plan.extract_au(group).unwrap() {
            assert!(reader.push(n, tag).unwrap().is_none());
        }
        let au = reader.finish_access_unit().unwrap().unwrap();
        for p in au.pictures() {
            assert_eq!(p.omnidirectional(), au.omnidirectional(p.layer_id()));
            assert_eq!(
                p.omnidirectional().generalized_cubemap_projection.is_some(),
                i == 1 && p.layer_id() == upper
            );
        }
    }
}

#[test]
fn subpicture_projection_is_not_a_whole_picture_and_must_agree_only_on_intersection() {
    let stream = first(include_bytes!("../../../../tests/vtm-subpic-id31.vvc"), 10);
    let sub = |id, data: &[u8]| {
        prefix(
            0,
            [&[133, 2 + data.len() as u8, 0x5a, id][..], data].concat(),
        )
    };
    let mut idr = stream[..6].to_vec();
    idr.insert(2, sub(0xe0, ERP));
    idr.insert(3, sub(0x60, CUBE));
    let mut reader = VvcAccessUnitAssembler::default();
    let sources = push(&mut reader, &idr).omnidirectional();
    assert_eq!(sources.equirectangular_projection, Some((2, 6)));
    assert_eq!(sources.generalized_cubemap_projection, Some((3, 6)));
    let mut readers = Readers::default();
    readers.picture(&idr, None);
    idr[3] = sub(0xe0, CUBE);
    readers.picture(&idr, Some(3));
}

// One region on the VTM stream's 128x96 cropped luma grid.
fn packed() -> Vec<u8> {
    let mut data = vec![155, 39, 0x40, 1];
    for n in [128u32, 96] {
        data.extend(n.to_be_bytes());
    }
    for n in [128u16, 96] {
        data.extend(n.to_be_bytes());
    }
    data.push(0);
    for n in [64u32, 48, 0, 0] {
        data.extend(n.to_be_bytes());
    }
    for n in [64u16, 48, 0, 0] {
        data.extend(n.to_be_bytes());
    }
    data
}

#[test]
fn checked_windows_and_chroma_use_the_target_picture_not_the_carrier_or_projected_aspect() {
    let base = first(TIMING, 8);
    let mut reader = Readers::default();
    for (index, value, ok) in [
        (13, 127, false), // packed picture width not a multiple
        (13, 255, false),
        (13, 128, true),
        (34, 63, false), // packed width at 4:2:0
        (40, 1, false),  // packed left
        (38, 1, false),  // packed top
        (24, 47, true),  // only the projected region has a different scale
        (9, 95, true),   // projected grid need not be a multiple of cropped size
    ] {
        let mut msg = packed();
        msg[index] = value;
        let mut units = base.clone();
        units.insert(2, prefix(0, FLAT.to_vec()));
        units.insert(3, prefix(0, nested(&msg)));
        reader.picture(&units, (!ok).then_some(3));
    }
    let mut msg = packed();
    msg[24] = 47;
    msg[36] = 47;
    for (transform, ok) in [(0, false), (3, false), (4, true), (7, true)] {
        msg[16] = transform << 1;
        let mut units = base.clone();
        units.insert(2, prefix(0, [FLAT, &msg].concat()));
        reader.picture(&units, (!ok).then_some(2));
    }
    // 2x horizontal and vertical packing units. Even relative coordinates
    // need not yield integer or chroma-aligned luma coordinates.
    let mut msg = packed();
    msg[12..16].copy_from_slice(&[1, 0, 0, 192]);
    for (left, ok) in [(0, true), (1, false), (2, false), (4, true)] {
        msg[40] = left;
        let mut units = base.clone();
        units.insert(2, prefix(0, [FLAT, &msg].concat()));
        reader.picture(&units, (!ok).then_some(2));
    }
}

#[test]
fn omitted_declarations_keep_geometry_failure_at_the_original_prefix() {
    let mut reader = Readers::default();
    for (msg, index, mask) in [(ERP, 3, 1), (ERP, 4, 1), (HEMI, 17, 0x80)] {
        let mut units = first(TIMING, 8);
        let mut data = [42, 1, 0x55].repeat(4096);
        data.extend(nested(msg));
        units.insert(2, prefix(0, data.clone()));
        reader.picture(&units, None);
        // For the hemisphere, the low bit of samples_minus1 is bit 7
        // of the last payload byte.
        let start = data.len() - msg.len();
        data[start + index] ^= mask;
        units[2] = prefix(0, data);
        reader.picture(&units, Some(2));
        reader.picture(&first(TIMING, 8), None);
    }
}

#[test]
fn rwp_guards_follow_the_same_luma_scale_as_their_own_region() {
    let mut reader = Readers::default();
    let mut msg = packed();
    msg[1] += 6;
    msg[12..16].copy_from_slice(&[1, 0, 0, 192]);
    msg[16] = 1; // guard band
    msg[38] = 8;
    msg[40] = 8;
    msg.extend([4, 4, 4, 4, 0x80, 0]);
    for i in 41..=44 {
        for width in [1, 2, 4] {
            let mut data = msg.clone();
            data[i] = width;
            let mut units = first(TIMING, 8);
            let mut payload = [42, 1, 0x55].repeat(4096);
            payload.extend(nested(&data));
            units.insert(2, prefix(0, FLAT.to_vec()));
            units.insert(3, prefix(0, payload));
            reader.picture(&units, (width != 4).then_some(3));
        }
    }
}
