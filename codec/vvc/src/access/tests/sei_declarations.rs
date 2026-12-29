//! H.266 D.8 and D.9 apply to the CVS, before temporal and layer extraction.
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

fn single(reader: &mut VvcAccessUnitAssembler<usize>, units: &[VvcNalUnit]) -> Result<(), usize> {
    for (i, n) in units.iter().enumerate() {
        assert!(reader.push(n.clone(), i).map_err(|_| i)?.is_none());
    }
    let mut at = None;
    let result = reader.finish_tracked(|&i| at = Some(i), Err, |_| {});
    assert!(result.map_err(|_| at.unwrap())?.is_some());
    Ok(())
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
