//! H.266 D.8–D.10 apply to the CVS, before temporal and layer extraction.
use super::*;

fn manifest(entries: &[(u16, u8)]) -> Vec<u8> {
    let mut m = vec![200, (2 + 3 * entries.len()) as u8];
    m.extend((entries.len() as u16).to_be_bytes());
    for &(target, description) in entries {
        m.extend(target.to_be_bytes());
        m.push(description);
    }
    m
}

fn indication(target: u16, byte: u8) -> Vec<u8> {
    let mut m = vec![201, 6];
    m.extend(target.to_be_bytes());
    m.extend([0, 0, 7, byte]);
    m
}

fn nested(data: &[u8]) -> Vec<u8> {
    let mut outer = vec![133, (1 + data.len()) as u8, 0x30];
    outer.extend(data);
    outer
}

fn picture(id: usize, messages: &[&[u8]]) -> Vec<VvcNalUnit> {
    let (range, index) = [(0..7, 5), (7..10, 1), (10..13, 1)][id].clone();
    let mut units = vtm()[range].to_vec();
    units.splice(index..index, messages.iter().map(|m| prefix(0, m.to_vec())));
    units
}

pub(super) fn single(
    reader: &mut VvcAccessUnitAssembler<usize>,
    units: &[VvcNalUnit],
) -> Result<(), usize> {
    for (i, n) in units.iter().enumerate() {
        assert!(reader.push(n.clone(), i).map_err(|_| i)?.is_none());
    }
    let mut at = None;
    let result = reader.finish_tracked(|&i| at = Some(i), Err, |_| {});
    assert!(result.map_err(|_| at.unwrap())?.is_some());
    Ok(())
}

const CREI: &[u8] = &[207, 0];

// SDI has explicit view IDs [1, 0] on layers 0 and 3. The CVS is
// allowed to carry only a subset of the views in the declaration.
const VIEWS: &[u8] = &[208, 4, 6, 0, 0x21, 0xa0];
const POSITIONS: &[u8] = &[180, 1, 0x4b]; // ue(v): 1, 1, 0
const ONE_VIEW: &[u8] = &[180, 1, 0xe0];

#[test]
fn vtm_24_acquisition_message_precedes_the_first_vcl() {
    // Insert this prefix SEI at byte 187 of vtm.vvc. DecoderApp
    // --OutputDecodedSEIMessagesFilename reports the 31-bit skew
    // mantissa 1879048193 and three unchanged decoded picture hashes.
    let camera = [
        179, 12, 0x95, 0x82, 9, 0xfe, 0, 0x0c, 0x1b, 0xee, 0, 0, 0, 0x30,
    ];
    let mut reader = VvcAccessUnitAssembler::default();
    let body = [VIEWS, &camera, POSITIONS].concat();
    single(&mut reader, &picture(0, &[&body])).unwrap();
    single(&mut reader, &picture(1, &[])).unwrap();
    single(&mut reader, &picture(2, &[])).unwrap();
    assert_eq!(physical(picture(0, &[&camera])).err(), Some(5));
    single(&mut reader, &picture(0, &[VIEWS])).unwrap();
    assert_eq!(single(&mut reader, &picture(1, &[&camera])), Err(1));
}

#[test]
fn acquisition_shares_the_view_count_but_has_its_own_cvs_declaration() {
    let cameras = [179, 1, 0x14]; // Both parameter sets absent, two views.
    let one = [179, 1, 0x30];
    let mut reader = VvcAccessUnitAssembler::default();
    for skip in [0, 4096] {
        let mut late = [42, 1, 0x59].repeat(skip);
        late.extend(cameras);
        assert_eq!(single(&mut reader, &picture(0, &[&late])), Err(5));
        assert_eq!(single(&mut reader, &picture(0, &[VIEWS, &one])), Err(6));
        single(&mut reader, &picture(0, &[VIEWS, POSITIONS])).unwrap();
        assert_eq!(single(&mut reader, &picture(1, &[&late])), Err(1));
        single(&mut reader, &picture(0, &[VIEWS, &late, POSITIONS])).unwrap();
        single(&mut reader, &picture(1, &[POSITIONS, &cameras])).unwrap();
        assert_eq!(
            single(&mut reader.clone(), &picture(2, &[&late, VIEWS])),
            Err(2)
        );
        // Same view count, different extension.
        assert_eq!(single(&mut reader, &picture(2, &[&[179, 1, 0x16]])), Err(1));
        single(&mut reader, &picture(0, &[&[208, 1, 0], &one])).unwrap();
    }
}

#[test]
fn multiview_declarations_persist_in_the_source_cvs() {
    let mut reader = VvcAccessUnitAssembler::default();
    for messages in [&[POSITIONS][..], &[POSITIONS, VIEWS], &[VIEWS, ONE_VIEW]] {
        let invalid = picture(0, messages);
        let expected = Some(if messages[0] == VIEWS { 6 } else { 5 });
        assert_eq!(single(&mut reader, &invalid).err(), expected);
        assert_eq!(physical(invalid).err(), expected);
    }
    single(&mut reader, &picture(0, &[])).unwrap();
    assert_eq!(single(&mut reader, &picture(1, &[VIEWS])), Err(1));
    single(&mut reader, &picture(0, &[VIEWS])).unwrap();
    assert_eq!(single(&mut reader, &picture(1, &[POSITIONS])), Err(1));
    single(&mut reader, &picture(0, &[VIEWS, POSITIONS])).unwrap();
    for bad in [&[180, 1, 0x55][..], &[208, 4, 6, 0, 0x20, 0xa0]] {
        assert_eq!(single(&mut reader.clone(), &picture(1, &[bad])), Err(1));
    }
    assert_eq!(
        single(&mut reader.clone(), &picture(1, &[POSITIONS, VIEWS])),
        Err(2)
    );
    single(&mut reader, &picture(1, &[POSITIONS])).unwrap();
    single(&mut reader, &picture(2, &[VIEWS, POSITIONS])).unwrap();
    // The same typed fields do not imply identical SEI payload bytes.
    let extended = |tail| [208, 2, 0, tail];
    single(&mut reader, &picture(0, &[&extended(0x60), ONE_VIEW])).unwrap();
    assert_eq!(single(&mut reader, &picture(1, &[&extended(0x70)])), Err(1));
    // No initial AU is available from an isolated parameter snapshot.
    let first = VvcAccessUnit::try_new(None, picture(0, &[])).unwrap();
    let mut cold = VvcAccessUnitAssembler::with_config(first.config().clone());
    single(&mut cold, &picture(1, &[POSITIONS])).unwrap();
    assert_eq!(single(&mut cold, &picture(2, &[&[208, 1, 0]])), Err(1));
}

#[test]
fn multiview_order_and_alpha_dependencies_survive_detail_omission() {
    // Layer 0 carries AUX_ALPHA for primary layer 1.
    let alpha = [208, 6, 5, 0, 4, 0, 0x41, 0];
    let cancel = [165, 1, 0xc0];
    let value = [165, 4, 0, 0, 0x80, 0x78];
    let reserved = [165, 4, 0x70, 0, 0x7f, 0xd0];
    for skip in [0, 4096] {
        let mut reader = VvcAccessUnitAssembler::default();
        let lead = [42, 1, 0x59].repeat(skip);
        let together = |a: &[u8], b: &[u8]| [lead.as_slice(), a, b].concat();
        single(&mut reader, &picture(0, &[&together(VIEWS, POSITIONS)])).unwrap();
        assert_eq!(
            single(&mut reader, &picture(1, &[&together(POSITIONS, VIEWS)])),
            Err(1)
        );
        for aci in [cancel.as_slice(), &value, &nested(&cancel), &nested(&value)] {
            single(&mut reader, &picture(0, &[&together(&alpha, aci)])).unwrap();
            single(&mut reader, &picture(1, &[aci])).unwrap();
            assert_eq!(single(&mut reader, &picture(2, &[aci, &alpha])), Err(2));
            assert_eq!(
                single(&mut reader, &picture(0, &[&together(VIEWS, aci)])),
                Err(5)
            );
            assert_eq!(
                single(&mut reader, &picture(0, &[&together(aci, &alpha)])),
                Err(5)
            );
        }
        single(&mut reader, &picture(0, &[&together(&reserved, VIEWS)])).unwrap();
    }
}

#[test]
fn multiview_source_checks_precede_discard_of_either_carrier_layer() {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../tests/vtm-ols.vvc"
    )))
    .unwrap();
    let mut idr: Vec<_> = stream.units()[..15].iter().map(|n| n.nal.clone()).collect();
    idr.insert(13, prefix(3, POSITIONS.to_vec()));
    idr.insert(7, prefix(0, VIEWS.to_vec()));
    let survey: VvcLayerSurvey = idr.iter().map(VvcNalUnit::header).collect();
    let group = physical(idr.clone()).unwrap();
    let mut too_many_layers = idr.clone();
    too_many_layers[7] = prefix(0, vec![208, 1, 0]);
    too_many_layers[14] = prefix(3, ONE_VIEW.to_vec());
    assert_eq!(physical(too_many_layers.clone()).err(), Some(7));
    let mut conflict = idr.clone();
    conflict[14] = prefix(3, ONE_VIEW.to_vec());
    assert_eq!(physical(conflict.clone()).err(), Some(14));
    for index in [0, 1] {
        let target = VvcOperatingPoint::try_new(index, 0).unwrap();
        let plan = survey.select(&group, Some(target), None).unwrap();
        assert!(
            plan.extract_au(too_many_layers.clone().into_iter().zip(0..).collect())
                .is_err()
        );
        assert!(
            plan.extract_au(conflict.clone().into_iter().zip(0..).collect())
                .is_err()
        );
        let mut reader = plan.assembler().unwrap();
        for (n, tag) in plan.extract_au(group.units().to_vec()).unwrap() {
            assert!(reader.push(n, tag).unwrap().is_none());
        }
        let au = reader.finish_access_unit().unwrap().unwrap();
        let present = |i| au.units().iter().any(|(n, _)| *n == idr[i]);
        assert_eq!(present(7), index == 0);
        assert_eq!(present(14), index == 1);
    }
}

#[test]
fn a_nested_aci_only_needs_an_alpha_layer_if_a_target_picture_is_present() {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../tests/vtm-ols.vvc"
    )))
    .unwrap();
    let units = stream.units();
    let cancel = prefix(3, nested(&[165, 1, 0xc0]));
    let mut first: Vec<_> = units[..15].iter().map(|n| n.nal.clone()).collect();
    first.insert(7, cancel.clone());
    assert_eq!(physical(first).err(), Some(7));
    // A second AU consisting of layer 0 alone has no picture in layer 3.
    let mut splitter = VvcAccessUnitSplitter::default();
    for (i, u) in units[..16].iter().enumerate() {
        splitter.push(u.nal.clone(), i).unwrap();
    }
    splitter.push(cancel, 16).unwrap();
    for (i, u) in units[16..18].iter().enumerate() {
        splitter.push(u.nal.clone(), i + 17).unwrap();
    }
    assert!(splitter.finish().unwrap().is_some());
}

fn crei_stream() -> Vec<VvcNalUnit> {
    VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../tests/vtm-crei.vvc"
    )))
    .unwrap()
    .units()
    .iter()
    .map(|n| n.nal.clone())
    .collect()
}

#[test]
fn a_cra_repeating_crei_does_not_restart_an_open_cvs() {
    // VTM 24.0, 64x64 flat 4:2:0, GOP and intra period 2,
    // SEIConstrainedRASL=1. IDR 0, CRA 2 and its RASL 1.
    let units = crei_stream();
    let mut reader = VvcAccessUnitAssembler::default();
    for range in [0..6, 6..12, 12..15] {
        single(&mut reader, &units[range]).unwrap();
    }
    let mut idr = units[..6].to_vec();
    idr.remove(2);
    single(&mut reader, &idr).unwrap();
    assert_eq!(single(&mut reader, &units[6..12]), Err(2));
    // The very same CRA as the first AU of the bitstream is a CVSS.
    let mut cold = VvcAccessUnitAssembler::default();
    single(&mut cold, &units[6..12]).unwrap();
    single(&mut cold, &units[12..]).unwrap();
}

#[test]
fn crei_constrains_the_rasl_ph_even_without_a_message_at_the_cra() {
    let units = crei_stream();
    let mut cra = units[6..12].to_vec();
    cra.remove(2);
    let mut leading = units[12..].to_vec();
    let mut reader = VvcAccessUnitAssembler::default();
    single(&mut reader, &units[..6]).unwrap();
    single(&mut reader, &cra).unwrap();
    single(&mut reader.clone(), &leading).unwrap();
    // VTM's VCL, references and DPH are unchanged. Disable the constraint
    // on DMVR at PH bit 33 (including the NAL header).
    leading[0] = edited(&leading[0], |ph| ph[2] ^= 0x40);
    assert_eq!(single(&mut reader.clone(), &leading), Err(0));
    let mut not_rasl = leading.clone();
    let mut header = not_rasl[1].header();
    header.nal_unit_type = VvcNaluType::RadlNut;
    not_rasl[1] = VvcNalUnit::try_new(header, not_rasl[1].payload().clone()).unwrap();
    single(&mut reader, &not_rasl).unwrap();
    // Removing both declarations is a valid unconstrained control.
    let mut idr = units[..6].to_vec();
    idr.remove(2);
    single(&mut reader, &idr).unwrap();
    single(&mut reader, &cra).unwrap();
    single(&mut reader, &leading).unwrap();
}

#[test]
fn crei_requires_the_first_picture_and_resets_only_at_a_cvs_boundary() {
    let mut reader = VvcAccessUnitAssembler::default();
    for skip in [0, 4096] {
        let mut late = [42, 1, 55].repeat(skip);
        late.extend(nested(CREI));
        let next = picture(1, &[&late]);
        let idr = picture(0, &[CREI]);
        single(&mut reader, &idr).unwrap();
        let mut branch = reader.clone();
        single(&mut reader, &next).unwrap();
        single(&mut branch, &picture(1, &[])).unwrap();
        single(&mut branch, &picture(2, &[CREI])).unwrap();
        // An IDR with no CREI ends that guarantee. A valid declaration
        // after a reserved, malformed or unrelated message is still late.
        let mut fresh = picture(0, &[&indication(207, 0x80)]);
        fresh.push(nal(VvcNaluType::SuffixSeiNut, &[207, 0, 0x80]));
        single(&mut reader, &fresh).unwrap();
        assert_eq!(single(&mut reader, &next), Err(1));
        single(&mut reader, &picture(0, &[&late])).unwrap();
        single(&mut reader, &picture(1, &[CREI])).unwrap();
        single(&mut reader, &picture(0, &[&[207, 1, 0]])).unwrap();
        assert_eq!(single(&mut reader, &next), Err(1));
    }
    // A parameter snapshot says nothing about declarations in an
    // unobserved first AU. An isolated P picture cannot imply absence.
    let first = VvcAccessUnit::try_new(None, picture(0, &[])).unwrap();
    let mut cold = VvcAccessUnitAssembler::with_config(first.config().clone());
    single(&mut cold, &picture(1, &[])).unwrap();
    single(&mut cold, &picture(2, &[CREI])).unwrap();
}

#[test]
fn the_first_crei_target_is_checked_before_removing_a_layer() {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../tests/vtm-ols.vvc"
    )))
    .unwrap();
    let mut idr: Vec<_> = stream.units()[..15].iter().map(|n| n.nal.clone()).collect();
    let survey: VvcLayerSurvey = idr.iter().map(VvcNalUnit::header).collect();
    let checked = physical(idr.clone()).unwrap();
    let base = survey.select(&checked, None, None).unwrap();
    let upper = survey
        .select(
            &checked,
            Some(VvcOperatingPoint::try_new(1, 0).unwrap()),
            None,
        )
        .unwrap();
    // This nested message is in PU 0 but only applies to layer 3.
    idr.insert(7, prefix(3, nested(CREI)));
    assert_eq!(physical(idr.clone()).err(), Some(7));
    assert!(
        base.extract_au(idr.clone().into_iter().zip(0..).collect())
            .is_err()
    );
    idr.insert(8, prefix(0, CREI.to_vec()));
    let full = physical(idr).unwrap().into_units();
    for plan in [base, upper] {
        let mut decoder = plan.assembler().unwrap();
        let mut seen = Vec::new();
        for (nal, tag) in plan.extract_au(full.clone()).unwrap() {
            if let VvcSyntax::Sei(messages) = nal.syntax() {
                let targets = messages.constrained_rasl_layers(nal.header().nuh_layer_id.get());
                if targets != 0 {
                    seen.push(targets);
                }
            }
            assert!(decoder.push(nal, tag).unwrap().is_none());
        }
        let au = decoder.finish_access_unit().unwrap().unwrap();
        assert_eq!(seen, [1 << au.layer_id().get()]);
    }
}

#[test]
fn a_nested_crei_can_address_one_of_multiple_subpictures() {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../tests/vtm-subpic-id31.vvc"
    )))
    .unwrap();
    let units: Vec<_> = stream.units().iter().map(|n| n.nal.clone()).collect();
    let mut second = units[6..].to_vec();
    // One two-bit ID, set to 3. The other subpicture has ID 1.
    let nested = prefix(0, vec![133, 4, 0x5a, 0xe0, 207, 0]);
    second.insert(0, nested.clone());
    for declared in [false, true] {
        let mut idr = units[..6].to_vec();
        if declared {
            idr.insert(2, nested.clone());
        }
        let mut reader = VvcAccessUnitSplitter::default();
        for (i, nal) in idr.into_iter().chain(second.clone()).enumerate() {
            reader.push(nal, i).unwrap();
        }
        let mut at = None;
        let end = reader.finish_tracked(|&i| at = Some(i), Err, |_| {});
        assert_eq!(end.is_ok(), declared);
        if !declared {
            assert_eq!(at, Some(6));
        }
    }
}

#[test]
fn first_au_requires_each_declaration_class_and_retains_exact_payloads() {
    let a = indication(4, 0x26);
    let b = indication(4, 0x27);
    let m = manifest(&[(4, 1), (256, 3)]);
    let another = indication(256, 0x70);
    let mut empty = VvcAccessUnitAssembler::default();
    single(&mut empty, &picture(0, &[])).unwrap();
    for late in [&m, &a] {
        assert_eq!(single(&mut empty.clone(), &picture(1, &[late])), Err(1));
    }
    let mut reader = VvcAccessUnitAssembler::default();
    single(&mut reader, &picture(0, &[&m])).unwrap();
    assert_eq!(single(&mut reader, &picture(1, &[&a])), Err(1));
    // A new IDR can replace both declarations. Within its CVS a new target is legal.
    single(&mut reader, &picture(0, &[&a, &m])).unwrap();
    let mut fork = reader.clone();
    single(&mut reader, &picture(1, &[&another, &a, &m])).unwrap();
    single(&mut fork, &picture(1, &[&indication(256, 0x71)])).unwrap();
    assert_eq!(single(&mut fork, &picture(2, &[&another])), Err(1));
    for bad in [b.clone(), manifest(&[(4, 2), (256, 3)]), indication(255, 7)] {
        assert_eq!(single(&mut reader.clone(), &picture(2, &[&bad])), Err(1));
    }
    single(&mut reader, &picture(2, &[&another])).unwrap();
    single(&mut reader, &picture(0, &[&b])).unwrap();
    single(&mut reader, &picture(1, &[&b])).unwrap();
}

#[test]
fn manifest_checks_are_order_independent_and_respect_reserved_descriptions() {
    let a = indication(4, 0x26);
    let b = indication(4, 0x27);
    for forbidden in [manifest(&[(4, 0)]), manifest(&[(260, 1)]), manifest(&[])] {
        for (messages, index) in [([&a[..], &forbidden[..]], 5), ([&forbidden, &a], 6)] {
            let units = picture(0, &messages);
            assert_eq!(physical(units.clone()).err(), Some(index));
            assert_eq!(
                single(&mut VvcAccessUnitAssembler::default(), &units),
                Err(index)
            );
        }
    }
    for description in [4, 255] {
        let reserved = manifest(&[(4, description)]);
        let mut reader = VvcAccessUnitAssembler::default();
        let units = picture(0, &[&a, &b, &reserved]);
        single(&mut reader, &units).unwrap();
        physical(units).unwrap();
        single(&mut reader, &picture(1, &[&a, &b])).unwrap();
    }
    // Identical parsed data does not permit rewriting an opaque extension.
    let extended = |tail| {
        let mut data = a.clone();
        data[1] += 1;
        data.push(tail);
        data
    };
    let mut reader = VvcAccessUnitAssembler::default();
    single(&mut reader, &picture(0, &[&extended(0x60)])).unwrap();
    assert_eq!(single(&mut reader, &picture(1, &[&extended(0x50)])), Err(1));
}

#[test]
fn independent_extraction_keeps_the_manifest_scope_of_the_checked_stream() {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../tests/vtm-grouped.vvc"
    )))
    .unwrap();
    let mut units: Vec<_> = stream.units()[..18].iter().map(|n| n.nal.clone()).collect();
    // The first AU suppresses all indications for payload type 4 (D.8.2).
    // AU 1 has no repeated manifest and two different indications.
    units.splice(
        14..14,
        [
            prefix(0, indication(4, 0x26)),
            prefix(0, indication(4, 0x27)),
        ],
    );
    units.insert(6, prefix(0, manifest(&[(4, 4)])));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut splitter = VvcAccessUnitSplitter::default();
    let mut groups = vec![];
    for (slot, unit) in units.into_iter().enumerate() {
        if let Some(group) = splitter.push(unit, slot).unwrap() {
            groups.push(group);
        }
    }
    let last = splitter.finish().unwrap().unwrap();
    assert_eq!(groups.len(), 1);
    let first = groups.pop().unwrap();
    let plan = survey
        .select(
            &first,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for au in [first, last] {
        for (nal, source) in plan.extract_au(au.into_units()).unwrap() {
            assert!(reader.push(nal, source).unwrap().is_none());
        }
        assert!(reader.finish_access_unit().unwrap().is_some());
    }
}

#[test]
fn repeated_declarations_cross_nal_and_nesting_boundaries_before_selection() {
    let m = manifest(&[(4, 1)]);
    let a = indication(4, 0x26);
    let b = indication(4, 0x27);
    let mut reader = VvcAccessUnitAssembler::default();
    single(&mut reader, &picture(0, &[&nested(&a), &m])).unwrap();
    single(&mut reader, &picture(1, &[&a, &nested(&m)])).unwrap();
    assert_eq!(single(&mut reader, &picture(2, &[&nested(&b)])), Err(1));

    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../tests/vtm-grouped.vvc"
    )))
    .unwrap();
    let units: Vec<_> = stream.units().iter().map(|n| n.nal.clone()).collect();
    let mut first = units[..13].to_vec();
    first.insert(11, prefix(1, m));
    first.insert(6, prefix(0, a));
    let survey: VvcLayerSurvey = first.iter().map(VvcNalUnit::header).collect();
    let intact = physical(first.clone()).unwrap();
    let plan = survey
        .select(
            &intact,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut changed = first.clone();
    changed.insert(13, prefix(1, b.clone()));
    assert_eq!(physical(changed.clone()).err(), Some(13));
    assert!(
        plan.extract_au(changed.into_iter().zip(0..).collect())
            .is_err()
    );
    assert!(plan.extract_au(intact.into_units()).is_ok());
    let mut splitter = VvcAccessUnitSplitter::default();
    let mut second = units[13..18].to_vec();
    second.insert(3, prefix(1, b));
    let slot = first.len() + 3;
    for (i, n) in first.into_iter().chain(second).enumerate() {
        splitter.push(n, i).unwrap();
    }
    let mut at = None;
    assert!(
        splitter
            .finish_tracked(|&i| at = Some(i), Err, |_| {})
            .is_err()
    );
    assert_eq!(at, Some(slot));
}
