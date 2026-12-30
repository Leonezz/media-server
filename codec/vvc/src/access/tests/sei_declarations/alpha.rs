//! H.274 §§8.19.2, 8.23.2. Layer identifiers differ from SDI indices.
use super::*;

// Primary layer 0 and AUX_ALPHA at layer 3. In reverse order, layer
// zero is the auxiliary picture, with a forward reference to index 1.
const PRIMARY: &[u8] = &[208, 6, 5, 0, 0, 0x30, 0x10, 0];
const ALPHA: &[u8] = &[208, 6, 5, 0, 4, 0, 0x41, 0];
const EIGHT: &[u8] = &[165, 4, 0, 0, 0x80, 0x78];
const TEN: &[u8] = &[165, 4, 4, 0, 32, 5];
const CANCEL: &[u8] = &[165, 1, 0xc0];
const RESERVED: &[u8] = &[165, 4, 0x70, 0, 0x7f, 0xd0];

#[test]
fn alpha_checks_only_certified_targets_at_their_actual_bit_depth() {
    // The VTM sequence has ten-bit luma, on the only activated layer.
    // No second layer needs to be present to check the target itself.
    for sdi in [PRIMARY, ALPHA] {
        let wrong = picture(0, &[sdi, EIGHT]);
        assert_eq!(physical(wrong.clone()).err(), Some(6));
        assert_eq!(
            single(&mut VvcAccessUnitAssembler::default(), &wrong),
            Err(6)
        );
    }
}

#[test]
fn omitted_alpha_preserves_value_position_and_scope_after_a_restart() {
    for lead in [vec![], [42, 1, 0x59].repeat(4096)] {
        for (value, expected) in [
            (TEN.to_vec(), Some(2)),
            (nested(TEN), Some(5)),
            (CANCEL.to_vec(), Some(2)),
            (RESERVED.to_vec(), None),
            (vec![165, 0], None),
        ] {
            let mut reader = VvcAccessUnitAssembler::default();
            let data = |m: &[u8]| [lead.as_slice(), m].concat();
            let initial = picture(0, &[PRIMARY, &data(&value)]);
            let au = VvcAccessUnit::try_new(None, initial.clone()).unwrap();
            let at = expected.map(|n| (6, n + lead.len() as u32));
            assert_eq!(au.alpha_channel_update(), at);
            assert_eq!(
                physical(initial.clone())
                    .unwrap()
                    .alpha_channel_update(VvcLayerId::BASE),
                at
            );
            single(&mut reader, &initial).unwrap();
            assert_eq!(
                single(&mut reader, &picture(1, &[&data(&nested(EIGHT))])),
                Err(1)
            );
            single(&mut reader, &picture(0, &[PRIMARY, &data(TEN)])).unwrap();
            single(&mut reader, &picture(1, &[&data(CANCEL)])).unwrap();
        }
    }
    // Missing CVSS history does not establish SDI roles. Likewise, the
    // mere presence of an unrelated AUX_ALPHA does not identify layer 0.
    let first = VvcAccessUnit::try_new(None, picture(0, &[])).unwrap();
    let mut cold = VvcAccessUnitAssembler::with_config(first.config().clone());
    single(&mut cold, &picture(1, &[EIGHT])).unwrap();
    // AUX_ALPHA layer 3 refers to index 2 (layer 5), not index 0.
    let unrelated = [208, 8, 9, 0, 0, 48, 16, 2, 20, 2];
    // Layer 0 claims primary and alpha roles under two SDI indices.
    let conflict = [208, 6, 5, 0, 4, 0, 64, 0];
    for sdi in [unrelated.as_slice(), &conflict] {
        physical(picture(0, &[sdi, EIGHT])).unwrap();
    }
}

#[test]
fn alpha_binding_precedes_projection_and_does_not_depend_on_the_sdi_carrier() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ols.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..15].iter().map(|n| n.nal.clone()).collect();
    units.insert(13, prefix(3, TEN.to_vec()));
    units.insert(7, prefix(0, PRIMARY.to_vec()));
    let layer = VvcLayerId::try_from(3).unwrap();
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let group = physical(units.clone()).unwrap();
    assert_eq!(group.alpha_channel_update(layer), Some((14, 2)));
    assert_eq!(group.alpha_channel_update(VvcLayerId::BASE), None);
    for index in [0, 1] {
        let target = VvcOperatingPoint::try_new(index, 0).unwrap();
        let plan = survey.select(&group, Some(target), None).unwrap();
        let mut reader = plan.assembler().unwrap();
        for (nal, src) in plan.extract_au(group.units().to_vec()).unwrap() {
            assert!(reader.push(nal, src).unwrap().is_none());
        }
        let au = reader.finish_access_unit().unwrap().unwrap();
        assert_eq!(au.sdi_update().is_some(), index == 0);
        assert_eq!(
            au.alpha_channel_update()
                .map(|(n, off)| (*au.units()[n].1.original(), off)),
            (index == 1).then_some((14, 2))
        );
    }
    units[14] = prefix(3, EIGHT.to_vec());
    assert_eq!(physical(units.clone()).err(), Some(14));
    units[14] = prefix(3, CANCEL.to_vec());
    units.insert(8, prefix(0, nested(TEN)));
    // An ACI for all layers conflicts with the later direct cancellation.
    assert_eq!(physical(units).err(), Some(15));
}

#[test]
fn non_overlapping_alpha_subpictures_still_share_the_same_luma_depth() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-subpic-id31.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..6].iter().map(|u| u.nal.clone()).collect();
    let scoped = |id: u8, msg: &[u8]| {
        prefix(
            0,
            [&[133, 2 + msg.len() as u8, 0x5a, (id << 6) | 0x20][..], msg].concat(),
        )
    };
    units.insert(2, prefix(0, PRIMARY.to_vec()));
    units.insert(3, scoped(3, CANCEL));
    // This VTM fixture uses eight-bit luma. Only the second of the
    // two disjoint scopes describes an active model.
    units.insert(4, scoped(1, EIGHT));
    let au = physical(units.clone()).unwrap();
    assert_eq!(au.alpha_channel_update(VvcLayerId::BASE), Some((3, 6)));
    units[4] = scoped(1, TEN);
    assert_eq!(
        single(&mut VvcAccessUnitAssembler::default(), &units),
        Err(4)
    );
    assert_eq!(physical(units).err(), Some(4));
}
