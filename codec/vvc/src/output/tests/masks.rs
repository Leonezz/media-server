//! VTM 24.0 two-layer AUs with independently packed H.274 §8.33.1
//! updates. In the spatial fixture only the larger picture is output.
use super::drap::prefix;
use super::*;
use crate::access::{VvcExtractionSource, VvcLayeredAccessUnit, VvcOperatingPoint};
use std::sync::Arc;
type Au = VvcLayeredAccessUnit<VvcExtractionSource<usize>>;
const GROUPED: &[u8] = include_bytes!("../../../tests/vtm-grouped.vvc");
const SPATIAL: &[u8] = include_bytes!("../../../tests/vtm-spatial.vvc");
const FULL: &[u8] = include_bytes!("../../../tests/vtm-tmvp-mixed.vvc");
const CHAIN: &[u8] = include_bytes!("../../../tests/vtm-ilrp-chain.vvc");
const AUX_BASE: &[u8] = &[208, 6, 5, 4, 0, 0, 0x30, 0];
// ID 0, one-bit identifiers, ten-bit samples, explicit value 1.
const NEW: &[u8] = &[217, 4, 0x36, 0x14, 0x80, 0x28];
const SAME: &[u8] = &[217, 4, 0x36, 0x14, 0, 0x28];
const KEEP: &[u8] = &[217, 4, 0x76, 0x14, 0x80, 0x28];
const CLEAR: &[u8] = &[217, 2, 0x36, 0x1c];
const INHERIT: &[u8] = &[217, 2, 0x36, 8];
const CANCEL: &[u8] = &[217, 1, 0xc0];

fn stream(spatial: bool, updates: &[&[u8]], eob: bool) -> Vec<Au> {
    let (stream, indexes, sdi): (_, &[usize], &[u8]) = if spatial {
        (FULL, &[11, 16, 21, 26, 31], AUX_BASE)
    } else {
        (GROUPED, &[6, 14, 19], &[208, 6, 5, 0, 0, 0x10, 0x30, 0])
    };
    let mut units = nals(stream);
    for (&index, &data) in indexes.iter().zip(updates).rev() {
        if data.is_empty() {
            continue;
        }
        let unit = prefix(u8::from(spatial), data.to_vec());
        let mut header = unit.header();
        header.nuh_temporal_id_plus1 = units[index].header().nuh_temporal_id_plus1;
        units.insert(
            index,
            VvcNalUnit::try_new(header, unit.payload().clone()).unwrap(),
        );
    }
    units.insert(6, prefix(0, sdi.to_vec()));
    if eob {
        units.push(nal(VvcNaluType::EobNut, &[]));
    }
    layered::projected_at(
        units,
        spatial.then(|| VvcOperatingPoint::try_new(1, 4).unwrap()),
    )
}

fn release(aus: &[Au]) -> Vec<VvcMaskOutput<usize>> {
    let mut order = VvcLayeredOutputOrder::default();
    let mut events = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        for pu in order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap() {
            events.extend(pu.batch.object_masks);
        }
    }
    events
}

fn applied(event: &VvcMaskOutput<usize>) -> &Arc<[VvcMaskPicture<usize>]> {
    let VvcMaskState::Applied(pictures) = &event.state else {
        panic!("{event:?}")
    };
    pictures
}

#[test]
fn htid_can_drop_only_the_auxiliary_layer_for_intermediate_output_pictures() {
    let run = |index: usize| {
        let mut units = nals(SPATIAL);
        let signal = prefix(1, KEEP.to_vec());
        let mut header = signal.header();
        header.nuh_temporal_id_plus1 = units[index].header().nuh_temporal_id_plus1;
        units.insert(
            index,
            VvcNalUnit::try_new(header, signal.payload().clone()).unwrap(),
        );
        units.insert(6, prefix(0, AUX_BASE.to_vec()));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let aus = layered::projected_at(units, Some(VvcOperatingPoint::try_new(1, 4).unwrap()));
        assert!(aus.iter().map(|a| a.pictures().len()).eq([2, 2, 1, 1, 1]));
        let mut order = VvcLayeredOutputOrder::default();
        let mut events = Vec::new();
        for au in &aus {
            let ids = au
                .pictures()
                .map(|p| p.poc() as usize * 2 + p.layer_id().get() as usize)
                .collect::<Vec<_>>();
            for pu in order.observe_au(au, &ids).unwrap() {
                events.extend(pu.batch.object_masks);
            }
        }
        events
    };
    let events = run(12);
    assert!(events.iter().map(|e| e.id).eq([1, 3, 5, 7, 9]));
    assert!(events.iter().all(|e| e.source.id == 1));
    assert!(
        events[1..4]
            .iter()
            .all(|e| e.state == VvcMaskState::Ignored)
    );
    assert!(Arc::ptr_eq(applied(&events[0]), applied(&events[4])));

    // POC 1 has no projected auxiliary PU. A declaration first received
    // there supplies no validated association to apply at POC 4.
    let events = run(27);
    assert!(events.iter().map(|e| e.id).eq([3, 5, 7, 9]));
    assert!(events.iter().all(|e| e.source.id == 3));
    assert!(events[..3].iter().all(|e| e.state == VvcMaskState::Ignored));
    assert_eq!(events[3].state, VvcMaskState::Unknown);
}

#[test]
fn mask_persistence_advances_at_release_even_for_a_picture_queued_earlier() {
    // POCs 0,4,2,1,3. The picture with POC 4 has no OMI and is already
    // queued before the first update for this primary layer arrives.
    let updates: &[&[u8]] = &[&[], &[], KEEP, NEW, &[]];
    assert!(release(&stream(true, updates, false)).is_empty());
    let aus = stream(true, updates, true);
    assert!(
        aus.iter()
            .map(|a| a.pictures().next().unwrap().poc())
            .eq([0, 4, 2, 1, 3])
    );
    let events = release(&aus);
    assert!(events.iter().map(|e| e.id).eq([7, 5, 9, 3]));
    for (i, event) in events.iter().enumerate() {
        let expected = if i == 0 { 7 } else { 5 };
        assert_eq!(event.source.id, expected);
        let pu = aus[expected / 2].pictures().nth(1).unwrap();
        assert_eq!(pu.object_mask_update(), Some((event.source.nal, 2)));
        assert_eq!(
            pu.object_mask_update(),
            aus[expected / 2].object_mask_update(pu.layer_id())
        );
        assert_eq!(event.source.rbsp_offset, 2);
        let pictures = applied(event);
        assert_eq!(pictures.len(), 1);
        assert_eq!(pictures[0].layer_id, VvcLayerId::BASE);
        assert_eq!(pictures[0].update, Some(event.source));
        assert_eq!(
            pictures[0].objects.as_deref().unwrap(),
            &[VvcMaskIdentity {
                mask_id: 0,
                origin: Some(event.source)
            }]
        );
    }
    assert!(Arc::ptr_eq(applied(&events[1]), applied(&events[3])));
    assert!(
        aus[1]
            .pictures()
            .nth(1)
            .unwrap()
            .object_mask_update()
            .is_none()
    );
}

#[test]
fn late_mask_errors_point_to_the_original_au_and_reset_the_transaction() {
    let other: &[u8] = &[217, 4, 0x36, 0x15, 0, 0x28];
    for bad in [INHERIT, SAME, other] {
        // The explicit update in the second decoded AU follows this one
        // at output. It cannot establish an object or an inherited update.
        let start: &[u8] = if bad == other { NEW } else { &[] };
        let aus = stream(true, &[start, NEW, &[], bad], true);
        let mut order = VvcLayeredOutputOrder::default();
        for (i, au) in aus[..4].iter().enumerate() {
            order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap();
        }
        let mut error = None;
        assert!(
            order
                .observe_au_tracked(&aus[4], &[8, 9], |id, signal| error = Some((id, signal)))
                .is_err()
        );
        let pu = aus[3].pictures().nth(1).unwrap();
        let (nal, offset) = pu.object_mask_update().unwrap();
        assert_eq!(offset, 2);
        assert!(nal >= aus[3].pictures().next().unwrap().units().len());
        assert_eq!(error, Some((7, VvcOrderSignal::ObjectMask(nal))));
        assert_eq!(order.retained_references().count(), 0);
        order.observe_au(&aus[0], &[10, 11]).unwrap();
    }
}

#[test]
fn mask_inheritance_and_continuity_are_independent_of_persistence() {
    let events = release(&stream(false, &[NEW, INHERIT, SAME], true));
    assert!(events.iter().map(|e| e.id).eq([0, 2, 4]));
    assert_eq!(applied(&events[1])[0].update, Some(events[0].source));
    assert!(Arc::ptr_eq(applied(&events[0]), applied(&events[1])));
    let latest = &applied(&events[2])[0];
    assert_eq!(latest.update, Some(events[2].source));
    assert_eq!(
        latest.objects.as_ref().unwrap()[0].origin,
        Some(events[0].source)
    );
    let events = release(&stream(false, &[KEEP, CANCEL, SAME], true));
    assert_eq!(events[1].state, VvcMaskState::Cancelled);
    assert_eq!(
        applied(&events[2])[0].objects.as_ref().unwrap()[0].origin,
        None
    );
    let events = release(&stream(false, &[CANCEL, INHERIT, CLEAR], true));
    assert_eq!(applied(&events[1])[0].update, None);
    assert_eq!(applied(&events[1])[0].objects, None);
    assert_eq!(applied(&events[2])[0].objects.as_deref(), Some(&[][..]));
    let events = release(&stream(false, &[NEW, CANCEL, INHERIT], true));
    let inherited = &applied(&events[2])[0];
    assert_eq!(inherited.update, Some(events[0].source));
    assert_eq!(
        inherited.objects.as_deref().unwrap(),
        &[VvcMaskIdentity {
            mask_id: 0,
            origin: None
        }]
    );
    assert_eq!(
        applied(&events[0])[0].objects.as_ref().unwrap()[0].origin,
        Some(events[0].source)
    );
    let events = release(&stream(false, &[KEEP, NEW], true));
    assert_eq!(events.len(), 2);
    assert_eq!(
        applied(&events[1])[0].objects.as_ref().unwrap()[0].origin,
        Some(events[1].source)
    );
}

#[test]
fn auxiliary_indexes_and_primary_picture_histories_are_independent() {
    // VTM OLS 2 has three 64x64 layers numbered 0, 2, 3. Layers 2 and
    // 3 are both output, e.g. one can itself serve as a mask picture.
    let run = |sdi: &[u8], messages: &[(usize, &[u8])]| {
        let mut units = nals(CHAIN);
        for &(i, msg) in messages.iter().rev() {
            let layer = units[i].header().nuh_layer_id.get();
            units.insert(i, prefix(layer, msg.to_vec()));
        }
        units.insert(6, prefix(0, sdi.to_vec()));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let mut order = VvcLayeredOutputOrder::default();
        let mut events = Vec::new();
        for (i, au) in layered::projected(units).iter().enumerate() {
            let ids = [3 * i, 3 * i + 1, 3 * i + 2];
            for pu in order.observe_au(au, &ids).unwrap() {
                events.extend(pu.batch.object_masks);
            }
        }
        events
    };
    // The same ID on two primary layers addresses different histories,
    // even when both declarations associate layer 0 as the mask.
    let events = run(
        &[208, 9, 9, 0, 12, 16, 66, 8, 0, 48, 8],
        &[(11, KEEP), (16, KEEP), (21, CANCEL), (28, SAME), (30, SAME)],
    );
    assert!(events.iter().map(|e| e.id).eq([1, 2, 4, 5, 7, 8]));
    assert_eq!(events[2].state, VvcMaskState::Cancelled);
    assert_eq!(events[3].source.id, 2);
    assert_eq!(
        applied(&events[4])[0].objects.as_ref().unwrap()[0].origin,
        None
    );
    assert_eq!(
        applied(&events[5])[0].objects.as_ref().unwrap()[0].origin,
        Some(events[1].source)
    );
    // Primary 3, auxiliary 0 and 2. Each explicitly signals raw ID zero.
    // Only index 1 updates in the second AU, only index 0 in the third.
    let events = run(
        &[208, 10, 9, 0, 12, 0, 130, 3, 0, 32, 192, 32],
        &[
            (16, &[217, 6, 21, 133, 32, 10, 144, 5]),
            (23, &[217, 4, 21, 130, 128, 5]),
            (30, &[217, 4, 21, 133, 0, 9]),
        ],
    );
    assert!(events.iter().map(|e| e.id).eq([2, 5, 8]));
    for (event, ids) in events.iter().zip([[2, 2], [2, 5], [8, 5]]) {
        let pictures = applied(event);
        assert!(pictures.iter().map(|p| p.layer_id.get()).eq([0, 2]));
        for (i, pic) in pictures.iter().enumerate() {
            assert_eq!(pic.update.unwrap().id, ids[i]);
            let object = pic.objects.as_ref().unwrap()[0];
            assert_eq!(object.mask_id, 2 * i as u32);
            assert_eq!(object.origin, Some(events[0].source));
        }
    }
    assert!(Arc::ptr_eq(
        applied(&events[0])[0].objects.as_ref().unwrap(),
        applied(&events[1])[0].objects.as_ref().unwrap()
    ));
}

#[test]
fn output_uses_nested_omi_after_the_sei_detail_limit_and_prior_discard() {
    let nested = |m: &[u8]| {
        let mut rbsp = [42, 1, 0x59].repeat(4096);
        rbsp.extend([133, 1 + m.len() as u8, 0x18]);
        rbsp.extend(m);
        rbsp
    };
    for update in [NEW, SAME] {
        let mut units = nals(GROUPED);
        let msg = prefix(0, nested(update));
        units.insert(6, msg.clone());
        units.insert(6, nal(VvcNaluType::RsvVcl4, &[0x80]));
        units.insert(6, prefix(0, vec![208, 6, 5, 0, 0, 0x10, 0x30, 0]));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let mut splitter = crate::access::VvcAccessUnitSplitter::default();
        let first = units
            .iter()
            .enumerate()
            .find_map(|(i, n)| splitter.push(n.clone(), i).unwrap())
            .unwrap();
        let offset = 4096 * 3 + 5;
        assert_eq!(
            first.object_mask_update(VvcLayerId::BASE),
            Some((8, offset))
        );
        assert_eq!(first.units()[8].0, msg);
        let aus = layered::projected(units);
        let (nal, rbsp) = aus[0].object_mask_update(VvcLayerId::BASE).unwrap();
        assert_eq!(rbsp, offset);
        assert_eq!(aus[0].units()[nal].0, msg);
        if update == NEW {
            let events = release(&aus);
            assert_eq!(events.len(), 1);
            let source = events[0].source;
            assert_eq!(
                (source.id, source.nal, source.rbsp_offset),
                (0, nal, offset)
            );
            assert_eq!(applied(&events[0])[0].update, Some(source));
            assert!(applied(&events[0])[0].objects.is_none());
        } else {
            let mut order = VvcLayeredOutputOrder::default();
            order.observe_au(&aus[0], &[0, 1]).unwrap();
            order.observe_au(&aus[1], &[2, 3]).unwrap();
            let mut at = None;
            assert!(
                order
                    .observe_au_tracked(&aus[2], &[4, 5], |id, signal| at = Some((id, signal)))
                    .is_err()
            );
            assert_eq!(at, Some((0, VvcOrderSignal::ObjectMask(nal))));
        }
    }
}

#[test]
fn removing_the_sdi_carrier_does_not_prove_a_missing_primary_association() {
    use crate::access::{VvcAccessUnitSplitter, VvcLayerSurvey};
    use crate::output::masks::{Budget, Queued};
    let mut units = nals(include_bytes!("../../../tests/vtm-ols.vvc"))[..15].to_vec();
    units.insert(13, prefix(3, KEEP.to_vec()));
    units.insert(7, prefix(0, vec![208, 6, 5, 12, 0, 0, 0x30, 0]));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut splitter = VvcAccessUnitSplitter::default();
    for (index, n) in units.into_iter().enumerate() {
        assert!(splitter.push(n, index).unwrap().is_none());
    }
    let source = splitter.finish().unwrap().unwrap();
    let layer = VvcLayerId::try_from(3).unwrap();
    assert_eq!(source.object_mask_update(layer), Some((14, 2)));
    let plan = survey
        .select(
            &source,
            Some(VvcOperatingPoint::try_new(1, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for (n, tag) in plan.extract_au(source.units().to_vec()).unwrap() {
        assert!(reader.push(n, tag).unwrap().is_none());
    }
    let au = reader.finish_access_unit().unwrap().unwrap();
    assert!(au.sdi_update().is_none());
    let mut budget = Budget::default();
    let mut events = Vec::new();
    Queued::capture(au.output_signals().masks, layer, &mut budget)
        .release(9, &mut None, &mut budget, &mut events)
        .unwrap();
    assert_eq!(events[0].state, VvcMaskState::Unknown);
    assert_eq!(au.object_mask_update(), Some((events[0].source.nal, 2)));
}

#[test]
fn prior_output_can_report_a_retired_layers_original_omi_or_discard_it() {
    for update in [KEEP, SAME] {
        let aus = stream(false, &[update], false);
        let mut layered = VvcLayeredOutputOrder::default();
        for (i, au) in aus.iter().enumerate() {
            let batches = layered.observe_au(au, &[2 * i, 2 * i + 1]).unwrap();
            assert!(batches.iter().all(|p| p.batch.object_masks.is_empty()));
        }
        for discard in [false, true] {
            let mut units = nals(&VTM[..306]);
            if discard {
                units[5] = edit(&units[5], |idr| idr[2] |= 0x08);
            }
            units.insert(5, prefix(0, SAME.to_vec()));
            let first = &assemble(units)[0];
            assert_eq!(first.object_mask_update(), Some((5, 2)));
            let mut order =
                VvcOutputOrder::from_pending_output(layered.clone().into_pending_output());
            let mut at = None;
            let result = order.observe_tracked(first, 6, |id, signal| at = Some((id, signal)));
            if !discard && update == SAME {
                assert!(result.is_err());
                let old = aus[0].object_mask_update(VvcLayerId::BASE).unwrap().0;
                assert_eq!(at, Some((0, VvcOrderSignal::ObjectMask(old))));
            } else {
                let events = result.unwrap().object_masks;
                assert_eq!(at, None);
                if discard {
                    assert!(events.iter().map(|e| e.id).eq([6]));
                } else {
                    assert!(events.iter().map(|e| e.id).eq([0, 2, 4, 6]));
                    assert_eq!(events[2].source.id, 0);
                }
                // No SDI in this new, complete single-layer CVS.
                assert_eq!(events.last().unwrap().state, VvcMaskState::Ignored);
            }
        }
    }
}

#[test]
fn persisted_mask_checks_the_current_au_geometry_and_ignores_missing_auxiliary_pictures() {
    use crate::output::masks::{Budget, Queued};
    let aus = stream(false, &[KEEP], false);
    let mut state = None;
    let mut budget = Budget::default();
    let mut events = Vec::new();
    let base = VvcLayerId::BASE;
    let geo = aus[0].mask_geometry();
    let input = aus[0]
        .output_signals(aus[0].pictures().next().unwrap().config(), &geo)
        .masks;
    Queued::capture(input, base, &mut budget)
        .release(7, &mut state, &mut budget, &mut events)
        .unwrap();
    let source = events[0].source;
    let spatial = stream(true, &[], false);
    // Cross-check with the actual VTM spatial dimensions. With primary
    // and auxiliary roles reversed the auxiliary picture is larger.
    let larger = spatial[0].mask_geometry();
    let mut following = aus[1]
        .output_signals(aus[1].pictures().next().unwrap().config(), &larger)
        .masks;
    following.layers = 1;
    Queued::capture(following, base, &mut budget)
        .release(8, &mut state, &mut budget, &mut events)
        .unwrap();
    assert_eq!(events[1].state, VvcMaskState::Ignored);
    assert_eq!(events[1].source, source);
    let restored = aus[2]
        .output_signals(aus[2].pictures().next().unwrap().config(), &geo)
        .masks;
    Queued::capture(restored, base, &mut budget)
        .release(9, &mut state, &mut budget, &mut events)
        .unwrap();
    assert!(Arc::ptr_eq(applied(&events[0]), applied(&events[2])));
    following.layers = 3;
    let error = Queued::capture(following, base, &mut budget)
        .release(10, &mut state, &mut budget, &mut events)
        .unwrap_err();
    let OutputError::Signal { id, signal, .. } = error else {
        panic!()
    };
    assert_eq!(
        (id, signal),
        (source.id, VvcOrderSignal::ObjectMask(source.nal))
    );
}
