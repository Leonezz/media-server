//! H.274 §§8.30.1–2. VTM 24.0 produces this PON verbatim. Its two SPO
//! payload type fields are corrected to the 12 bits used by H.274 V4.
use super::*;
use VvcProcessingUpdateKind as Kind;

const ORDER: &[u8] = &[213, 10, 7, 128, 3, 1, 38, 0, 129, 32, 1, 64];
const PON: &[u8] = &[214, 10, 0, 7, 0, 1, 144, 4, 1, 144, 0, 200];
const VTM24: &[u8] = &[213, 10, 7, 128, 3, 0, 147, 0, 64, 72, 0, 80];

fn entry(bits: usize, data: &[u8]) -> Vec<u8> {
    // Wrapped registered user data, order zero.
    let mut body = vec![7, 128, 1, 128, 9, 0, (bits - 1) as u8];
    body.extend(&data[..bits.div_ceil(8)]);
    if !bits.is_multiple_of(8) {
        *body.last_mut().unwrap() |= 0xff >> (bits % 8);
    }
    body.push(0x40);
    [vec![213, body.len() as u8], body].concat()
}
fn wrapped(data: &[u8]) -> Vec<u8> {
    let n = data.len() as u8;
    [vec![214, n + 6, 0, 7, 0, 0, 4, n], data.to_vec()].concat()
}

#[test]
fn processing_order_child_binds_by_target_order_type_and_prefix_not_carrier_order() {
    let mut wrong = PON.to_vec();
    wrong[5] = 0;
    for skip in [0, 4096] {
        let mut leading = [42, 1, 0x42].repeat(skip);
        leading.extend(nested(PON));
        let au = VvcAccessUnit::try_new(None, picture(0, &[&leading, ORDER])).unwrap();
        let updates = au.processing_updates().collect::<Vec<_>>();
        assert_eq!(updates.len(), 2);
        assert_eq!(
            (updates[0].nal, updates[0].rbsp_offset, updates[0].kind),
            (5, (skip * 3 + 5) as u32, Kind::Nesting)
        );
        assert_eq!(
            updates[1].kind,
            Kind::Order {
                po_id: 7,
                ignored: false
            }
        );
        assert!(updates.iter().all(|u| u.whole_picture));
        let mut broken = [42, 1, 0x42].repeat(skip);
        broken.extend(nested(&wrong));
        assert_eq!(physical(picture(0, &[&broken, ORDER])).err(), Some(5));
        assert_eq!(
            single(
                &mut VvcAccessUnitAssembler::default(),
                &picture(0, &[ORDER, &broken])
            ),
            Err(6)
        );
    }
    // A missing chain does not make an unrelated child invalid. When a
    // matching chain exists, only one child has to be associated.
    wrong[3] = 8;
    physical(picture(0, &[ORDER, &wrong])).unwrap();
    let mut many = vec![214, 15, 1, 7, 8, 1, 0, 149, 1, 0xc0];
    many.extend(&PON[5..]);
    physical(picture(0, &[ORDER, &many])).unwrap();
    many[10] = 0;
    assert_eq!(physical(picture(0, &[ORDER, &many])).err(), Some(6));
    // The ATC stage is unwrapped. The identical tuple passes the three
    // §8.30.2.2 predicates, without applying this ATC to the outer picture.
    let msg = [214, 7, 0, 7, 0, 0, 147, 1, 18];
    let au = VvcAccessUnit::try_new(None, picture(0, &[ORDER, &msg])).unwrap();
    assert!(au.alternative_transfer_update().is_none());
    let mut changed = ORDER.to_vec();
    changed[5] ^= 0x80;
    assert_eq!(physical(picture(0, &[ORDER, &changed])).err(), Some(6));
}

#[test]
fn processing_order_bits_include_epbs_short_and_maximal_payloads() {
    let mut data = [0; 32];
    data[2] = 1;
    data[3] = 0x80;
    for bits in [25, 255, 256] {
        let order = entry(bits, &data);
        let mut matching = data;
        if bits < 256 {
            matching[bits / 8] ^= 0x80 >> (bits % 8);
        }
        let ok = wrapped(&matching);
        let mut bad = data;
        bad[(bits - 1) / 8] ^= 0x80 >> ((bits - 1) % 8);
        let short = wrapped(&data[..(bits - 1) / 8]);
        for n in [0, 4096] {
            let mut raw = [42, 1, 0x59].repeat(n);
            raw.extend(nested(&order));
            let mut r = VvcAccessUnitAssembler::default();
            single(&mut r, &picture(0, &[&raw])).unwrap();
            single(&mut r.clone(), &picture(1, &[&ok])).unwrap();
            assert_eq!(
                single(&mut r.clone(), &picture(1, &[&wrapped(&bad)])),
                Err(1)
            );
            assert_eq!(single(&mut r, &picture(1, &[&short])), Err(1));
        }
    }
}

#[test]
fn processing_order_clvs_shape_start_evidence_and_recovery() {
    let mut r = VvcAccessUnitAssembler::default();
    single(&mut r, &picture(0, &[])).unwrap();
    assert_eq!(single(&mut r, &picture(1, &[ORDER])), Err(1));
    single(&mut r, &picture(0, &[ORDER])).unwrap();
    let mut changed = ORDER.to_vec();
    changed[3] |= 15; // reserved zero bits do not enter the signature
    single(&mut r.clone(), &picture(1, &[&changed])).unwrap();
    changed[3] = 0;
    assert_eq!(single(&mut r.clone(), &picture(1, &[&changed])), Err(1));
    single(&mut r, &picture(0, &[&changed, PON])).unwrap();
    let mut next = ORDER.to_vec();
    next[2] = 8;
    next[6] |= 1;
    next[1] += 2;
    next.splice(11..11, [7, 18]);
    assert_eq!(physical(picture(0, &[ORDER, &next])).err(), Some(6));
    // An unreadable first SPO cannot prove absence. A cold picture with
    // only out-of-band parameter sets likewise has no such evidence.
    let mut first = VvcAccessUnitAssembler::default();
    let au = depth_picture(&mut first, picture(0, &[VTM24]));
    assert_eq!(
        au.processing_updates().next().unwrap().kind,
        Kind::InvalidOrder
    );
    single(&mut first, &picture(1, &[ORDER])).unwrap();
    let mut cold = VvcAccessUnitAssembler::with_config(au.config().clone());
    single(&mut cold, &picture(1, &[PON])).unwrap();
    let mut wrong = ORDER.to_vec();
    wrong[10] = 2;
    assert_eq!(single(&mut cold.clone(), &picture(2, &[&wrong])), Err(1));
    single(&mut cold, &picture(2, &[ORDER])).unwrap();
}

#[test]
fn processing_order_every_prefix_variant_must_match_earlier_and_later_containers() {
    let data = [0, 0, 1, 0x80];
    let a = entry(25, &data);
    let b = entry(26, &data);
    let bad = entry(26, &[0, 0, 1, 0xc0]);
    let mut r = VvcAccessUnitAssembler::default();
    single(&mut r, &picture(0, &[&a])).unwrap();
    single(&mut r, &picture(1, &[&wrapped(&data)])).unwrap();
    single(&mut r.clone(), &picture(2, &[&b])).unwrap();
    assert_eq!(single(&mut r, &picture(2, &[&bad])), Err(1));
    single(&mut r, &picture(0, &[&a, &bad])).unwrap();
    assert_eq!(single(&mut r, &picture(1, &[&wrapped(&data)])), Err(1));
}

#[test]
fn processing_order_partial_targets_do_not_claim_whole_picture() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-subpic-id31.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..6].iter().map(|u| u.nal.clone()).collect();
    let mut wrong = PON.to_vec();
    wrong[5] = 0;
    let parts = [
        &[133, 14, 0x5a, 0xe0][..],
        ORDER,
        &[133, 14, 0x5a, 0x60],
        &wrong,
    ]
    .concat();
    units.insert(2, prefix(0, parts.clone()));
    let group = physical(units).unwrap();
    let updates = group
        .processing_updates(VvcLayerId::BASE)
        .collect::<Vec<_>>();
    assert_eq!(updates.len(), 2);
    assert!(updates.iter().all(|e| !e.whole_picture));
    assert_eq!(physical(picture(0, &[&parts])).err(), Some(5));
}

#[test]
fn processing_order_checks_unselected_sources_before_extraction_and_tracks_projected_payloads() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ols.vvc").as_slice())
            .unwrap();
    let mut idr: Vec<_> = stream.units()[..15].iter().map(|u| u.nal.clone()).collect();
    let mut other = ORDER.to_vec();
    other[3] = 0;
    idr.insert(13, prefix(3, other));
    idr.insert(7, prefix(0, ORDER.to_vec()));
    let survey: VvcLayerSurvey = idr.iter().map(VvcNalUnit::header).collect();
    let src = physical(idr.clone()).unwrap();
    let mut conflict = idr.clone();
    conflict[7] = prefix(0, nested(ORDER));
    assert_eq!(physical(conflict.clone()).err(), Some(14));
    let mut broken = idr.clone();
    let mut bad = PON.to_vec();
    bad[5] = 9;
    broken.insert(15, prefix(3, bad));
    assert_eq!(physical(broken.clone()).err(), Some(15));
    for (i, layer, source) in [(0, 0u8, 7), (1, 3u8, 14)] {
        let layer = VvcLayerId::try_from(layer).unwrap();
        let p = survey
            .select(&src, Some(VvcOperatingPoint::try_new(i, 0).unwrap()), None)
            .unwrap();
        for bad in [&conflict, &broken] {
            assert!(
                p.extract_au(bad.iter().cloned().zip(0..).collect())
                    .is_err()
            );
        }
        let mut reader = p.assembler().unwrap();
        for (nal, tag) in p.extract_au(src.units().to_vec()).unwrap() {
            assert!(reader.push(nal, tag).unwrap().is_none());
        }
        let au = reader.finish_access_unit().unwrap().unwrap();
        let update = au.processing_updates().next().unwrap();
        assert_eq!(au.units()[update.nal].1.original(), &source);
        assert_eq!(src.processing_updates(layer).next().unwrap().nal, source);
    }
}

#[test]
fn processing_order_layered_local_sources_are_indices_in_the_whole_au() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ilrp.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..13].iter().map(|u| u.nal.clone()).collect();
    units.insert(11, prefix(1, PON.to_vec()));
    units.insert(6, prefix(0, nested(ORDER)));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let group = physical(units).unwrap();
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&group, None, None).unwrap() else {
        panic!()
    };
    let mut reader = plan.assembler().unwrap();
    for (nal, tag) in plan.extract_au(group).unwrap() {
        reader.push(nal, tag).unwrap();
    }
    let au = reader.finish().unwrap().unwrap();
    for (i, pu) in au.pictures().enumerate() {
        let updates = pu.processing_updates().collect::<Vec<_>>();
        assert_eq!(updates.len(), 1 + i);
        assert_eq!(
            updates,
            au.processing_updates(pu.layer_id()).collect::<Vec<_>>()
        );
        assert_eq!(*au.units()[updates[0].nal].1.original(), 6);
        if i == 1 {
            assert_eq!(*au.units()[updates[1].nal].1.original(), 12);
        }
    }
}

#[test]
fn processing_order_projected_away_first_carrier_is_not_negative_evidence() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ols.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..20].iter().map(|u| u.nal.clone()).collect();
    units.insert(18, prefix(3, ORDER.to_vec()));
    let mut control = VvcAccessUnitSplitter::default();
    for (i, n) in units.iter().enumerate() {
        control.push(n.clone(), i).unwrap();
    }
    let mut at = None;
    assert!(
        control
            .finish_tracked(|&i| at = Some(i), Err, |_| {})
            .is_err()
    );
    assert_eq!(at, Some(18));
    // In the real input the first PO is carried by layer zero for both
    // layers. The next AU restates the same ID locally on layer three.
    units.insert(7, prefix(0, nested(ORDER)));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut source = VvcAccessUnitSplitter::default();
    let mut groups = Vec::new();
    for (i, n) in units.into_iter().enumerate() {
        groups.extend(source.push(n, i).unwrap());
    }
    groups.extend(source.finish().unwrap());
    assert_eq!(groups.len(), 2);
    let layer = VvcLayerId::try_from(3u8).unwrap();
    let plan = survey
        .select(
            &groups[0],
            Some(VvcOperatingPoint::try_new(1, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for (i, au) in groups.into_iter().enumerate() {
        let update = au.processing_updates(layer).next().unwrap();
        assert_eq!(au.units()[update.nal].1, [7, 19][i]);
        for (nal, tag) in plan.extract_au(au.into_units()).unwrap() {
            assert!(reader.push(nal, tag).unwrap().is_none());
        }
        let chosen = reader.finish_access_unit().unwrap().unwrap();
        assert_eq!(chosen.processing_updates().count(), i);
        if i == 1 {
            let u = chosen.processing_updates().next().unwrap();
            assert_eq!(chosen.units()[u.nal].1.original(), &19);
        }
    }
}

#[test]
fn processing_order_pu_limit_covers_repeated_children_of_distinct_pon_targets() {
    let mut children = vec![];
    for id in 0..4 {
        let mut pon = PON.to_vec();
        pon[3] = id;
        children.extend(pon);
    }
    for skip in [0, 4096] {
        let mut body = [42, 1, 0x59].repeat(skip);
        let mut wrapper = nested(&children);
        wrapper[2] = 0x24; // sn_all_layers_flag and ue(v)=3 for four children
        body.extend(wrapper);
        physical(picture(0, &[&body])).unwrap();
        // Identical CLLI without a wrapper is the fifth occurrence.
        assert_eq!(physical(picture(0, &[&body, &PON[6..]])).err(), Some(6));
    }
}

#[test]
fn processing_order_late_evidence_has_a_budget_and_identical_records_are_shared() {
    // A cold P/B segment may only later supply the targeted declarations.
    // Use every target and child slot, then repeat or replace the evidence.
    let container = |country| {
        let mut body = vec![u8::MAX];
        body.extend(0..=u8::MAX);
        body.push(u8::MAX);
        for stage in 0..=u8::MAX {
            body.extend([stage, 4, 1, country]);
        }
        let mut raw = vec![214];
        raw.resize(1 + body.len() / 255, 255);
        raw.push((body.len() % 255) as u8);
        raw.extend(body);
        raw
    };
    let first = VvcAccessUnit::try_new(None, picture(0, &[])).unwrap();
    let mut cold = VvcAccessUnitAssembler::with_config(first.config().clone());
    let a = container(0);
    let b = container(1);
    // 256 target orders and 256 stages in one PON, all fixed matches.
    let orders: Vec<u8> = (0..=u8::MAX)
        .flat_map(|id| [213, 7, id, 128, 1, 128, 8, id, 64])
        .collect();
    VvcAccessUnit::try_new(None, picture(0, &[&orders, &a])).unwrap();
    // Also exhaust the prefix-dependent case, where all 128 entries
    // are examined and each target must retain the matching evidence.
    let mut prefixed = Vec::new();
    for id in 0..=u8::MAX {
        prefixed.extend([213, 255, 255, 134, id, 128, 255]);
        prefixed.extend([128, 9, id].repeat(128));
        prefixed.extend([7, 0].repeat(128));
        prefixed.push(64);
    }
    let matched = VvcAccessUnit::try_new(None, picture(0, &[&prefixed, &a])).unwrap();
    assert_eq!(
        matched
            .processing_updates()
            .filter(|u| matches!(u.kind, Kind::Order { ignored: false, .. }))
            .count(),
        256
    );
    assert_eq!(physical(picture(0, &[&prefixed, &b])).err(), Some(6));
    single(&mut cold, &picture(1, &[&a])).unwrap();
    single(&mut cold.clone(), &picture(2, &[&a])).unwrap();
    assert_eq!(single(&mut cold, &picture(2, &[&b])), Err(1));
    single(&mut cold, &picture(0, &[&b])).unwrap();
}

#[test]
fn processing_order_ignored_entries_still_count_across_nals() {
    // 128 entries, reserved po_parameter_type_idc. Each NAL fits individually.
    let mut order = vec![213, 255, 134, 7, 128, 255];
    order.extend([1, 38, 0].repeat(127));
    order.extend([1, 166, 1, 0xf8, 0x1c]); // NNPFA, then the ignored complexity.
    let mut batch = Vec::new();
    for id in 0..=u8::MAX {
        order[3] = id;
        batch.extend_from_slice(&order);
    }
    let au = VvcAccessUnit::try_new(None, picture(0, &[&batch])).unwrap();
    assert_eq!(
        au.processing_updates()
            .filter(|u| matches!(u.kind, Kind::Order { ignored: true, .. }))
            .count(),
        256
    );
    assert_eq!(physical(picture(0, &[&batch, &batch])).err(), Some(6));
}

#[test]
fn processing_order_promotion_exposes_distinct_local_and_physical_offsets() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ols.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..15].iter().map(|u| u.nal.clone()).collect();
    units.insert(7, prefix(0, nested(ORDER)));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let src = physical(units).unwrap();
    let update = src.processing_updates(VvcLayerId::BASE).next().unwrap();
    assert_eq!((update.nal, update.rbsp_offset), (7, 5));
    let plan = survey
        .select(&src, Some(VvcOperatingPoint::try_new(0, 0).unwrap()), None)
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for (n, t) in plan.extract_au(src.into_units()).unwrap() {
        reader.push(n, t).unwrap();
    }
    let chosen = reader.finish_access_unit().unwrap().unwrap();
    let local = chosen.processing_updates().next().unwrap();
    assert_eq!((local.kind, local.rbsp_offset), (update.kind, 2));
    assert_eq!(*chosen.units()[local.nal].1.original(), 7);
}
