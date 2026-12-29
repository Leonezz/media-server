//! H.274 §8.18.1/2 independently packed deltas on real access units.
use super::drap::prefix;
use super::*;
use std::sync::Arc;

// Assign 3 twice, with an empty string at 255. Object 1 receives a box
// and label 2, object 255 gets label 255, then 1 is relabelled 3.
const FIRST: &[u8] = &[
    202, 30, 31, 226, 16, 97, 0, 0, 128, 0, 0, 32, 98, 0, 34, 92, 0, 8, 0, 6, 0, 10, 0, 13, 192, 0,
    0, 128, 32, 16, 2, 72,
];
// Change label 3 and keep tracking object 1 without a new label ID or box.
const FRESH: &[u8] = &[202, 7, 31, 228, 64, 99, 0, 72, 64];
const STOP: &[u8] = &[202, 3, 27, 233, 96];
const RESTORE: &[u8] = &[202, 3, 27, 233, 16];
const BOX_CANCEL: &[u8] = &[202, 3, 27, 233, 56];
const LABEL_CANCEL: &[u8] = &[202, 3, 31, 228, 78];
const EMPTY: &[u8] = &[202, 2, 27, 248];
const CANCEL: &[u8] = &[202, 1, 0xc0];
const RPR: &[u8] = include_bytes!("../../../tests/vtm-rpr-p.vvc");
const LARGE: &[u8] = &[202, 13, 27, 233, 32, 0, 0, 3, 0, 0, 0, 0, 30, 0, 4];
const GROUPED: &[u8] = include_bytes!("../../../tests/vtm-grouped.vvc");

fn applied(event: &VvcRegionsOutput<usize>) -> &Arc<VvcRegions<usize>> {
    let VvcRegionsState::Applied(table) = &event.state else {
        panic!("{event:?}")
    };
    table
}

fn stream(data: &[u8], updates: &[&[u8]], eob: bool) -> Vec<VvcAccessUnit> {
    let mut units = nals(data);
    let vcl = units
        .iter()
        .enumerate()
        .filter_map(|(i, n)| n.header().nal_unit_type.is_vcl().then_some(i))
        .collect::<Vec<_>>();
    for (&at, &update) in vcl.iter().zip(updates).rev() {
        if !update.is_empty() {
            let unit = prefix(0, update.to_vec());
            let mut header = unit.header();
            header.nuh_temporal_id_plus1 = units[at].header().nuh_temporal_id_plus1;
            units.insert(
                at,
                VvcNalUnit::try_new(header, unit.payload().clone()).unwrap(),
            );
        }
    }
    if eob {
        units.push(nal(VvcNaluType::EobNut, &[]));
    }
    assemble(units)
}

fn release(aus: &[VvcAccessUnit]) -> Vec<VvcRegionsOutput<usize>> {
    let mut order = VvcOutputOrder::default();
    let mut events = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        events.extend(order.observe(au, i).unwrap().annotated_regions);
    }
    events
}

#[test]
fn assignments_follow_bump_order_and_keep_each_original_update_ordinal() {
    // Decode POCs 7,3,1,0,2,5,4,6,11,9,8,10. The already queued POC 7
    // first learns of its inherited annotations at the eventual release.
    let updates: &[&[u8]] = &[
        &[],
        STOP,
        &[],
        FIRST,
        FRESH,
        BOX_CANCEL,
        RESTORE,
        LABEL_CANCEL,
        &[],
        EMPTY,
        CANCEL,
        RESTORE,
    ];
    let pending = release(&stream(VVENC_B, updates, false));
    let aus = stream(VVENC_B, updates, true);
    let events = release(&aus);
    assert_eq!(pending, events[..7]);
    assert!(
        events
            .iter()
            .map(|e| e.id)
            .eq([3, 2, 4, 1, 6, 5, 7, 0, 10, 9, 11, 8])
    );
    for event in &events {
        let s = event.source;
        assert_eq!(
            aus[s.id].annotated_regions_update(),
            Some((s.nal, s.rbsp_offset))
        );
    }
    assert!(aus[0].annotated_regions_update().is_none());
    let first = applied(&events[0]);
    assert_eq!(first.format.confidence_bits, Some(16));
    assert_eq!(first.labels[&3].update, 2);
    assert_eq!(first.labels[&255].update, 1);
    assert!(first.objects().map(|(id, _)| id).eq([1, 255]));
    let obj = first.object(1).unwrap();
    assert_eq!(obj.source.update, 2);
    let (label, src) = obj.label.unwrap();
    assert_eq!((label, src.message.id, src.update), (3, 3, 2));
    let (rect, src) = obj.bounding_box.unwrap();
    assert_eq!((src.message.id, src.update), (3, 0));
    assert_eq!(rect.minimum_size(), (8, 10));
    assert_eq!(rect.ar_partial_object_flag, Some(true));
    assert_eq!(rect.ar_object_confidence, Some(49152));
    assert!(Arc::ptr_eq(first, applied(&events[1])));
    let changed = applied(&events[2]);
    assert_eq!(changed.labels[&3].message.id, 4);
    assert_eq!(changed.labels[&255], first.labels[&255]);
    assert_eq!(changed.object(1).unwrap().source.message.id, 4);
    assert_eq!(changed.object(1).unwrap().label, obj.label);
    assert_eq!(changed.object(1).unwrap().bounding_box, obj.bounding_box);
    assert!(applied(&events[3]).object(1).is_none());
    assert_eq!(
        applied(&events[4]).object(1).unwrap().bounding_box,
        obj.bounding_box
    );
    assert!(
        applied(&events[5])
            .object(1)
            .unwrap()
            .bounding_box
            .is_none()
    );
    let unassigned = applied(&events[6]);
    assert!(!unassigned.labels.contains_key(&3));
    assert_eq!(unassigned.object(1).unwrap().label, obj.label);
    assert!(Arc::ptr_eq(unassigned, applied(&events[7])));
    assert_eq!(events[7].source.id, 7);
    assert_eq!(events[8].state, VvcRegionsState::Cancelled);
    assert!(applied(&events[9]).labels.is_empty());
    assert!(applied(&events[9]).object(1).is_none());
    let new = applied(&events[10]).object(1).unwrap();
    assert_eq!((new.label, new.bounding_box), (None, None));
    assert!(Arc::ptr_eq(applied(&events[10]), applied(&events[11])));
}

#[test]
fn inherited_extent_uses_current_pps_and_reports_the_original_sei() {
    // 192x128 -> 96x64 -> 192x128 (4:2:0). Even a zero-width box at
    // x=48 is outside the second picture. Its neighbour (47,31) fits.
    const TINY: &[u8] = &[202, 13, 27, 233, 32, 1, 240, 2, 240, 0, 16, 0, 30, 0, 4];
    let mut order = VvcOutputOrder::default();
    for next in [&[][..], EMPTY, RESTORE] {
        let aus = stream(RPR, &[LARGE, next], true);
        assert!(aus.iter().map(|au| au.config().width()).eq([192, 96, 192]));
        let (source, _) = aus[0].annotated_regions_update().unwrap();
        order.observe(&aus[0], 73).unwrap();
        let mut at = None;
        let result = order.observe_tracked(&aus[1], 74, |id, signal| at = Some((id, signal)));
        assert!(result.is_err());
        assert_eq!(at, Some((73, VvcOrderSignal::AnnotatedRegions(source))));
        assert_eq!(order.retained_references().count(), 0);
    }
    for next in [TINY, STOP, BOX_CANCEL, CANCEL] {
        let aus = stream(RPR, &[LARGE, next, RESTORE], true);
        let mut events = Vec::new();
        for (id, au) in aus.iter().enumerate() {
            events.extend(order.observe(au, id).unwrap().annotated_regions);
        }
        let restored = applied(events.last().unwrap()).object(1).unwrap();
        let source = restored.bounding_box.map(|(_, s)| s.message.id);
        assert_eq!(
            source,
            match next {
                TINY => Some(1),
                STOP => Some(0),
                _ => None,
            }
        );
    }
}

#[test]
fn nested_sources_address_the_entire_au_and_layers_have_separate_tables() {
    let mut units = nals(GROUPED);
    let mut all = vec![133, 1 + FIRST.len() as u8, 0x30];
    all.extend(FIRST);
    units.insert(16, prefix(1, BOX_CANCEL.to_vec()));
    units.insert(14, prefix(0, FRESH.to_vec()));
    units.insert(6, prefix(0, all));
    units.insert(6, nal(VvcNaluType::RsvVcl4, &[0x80]));
    units.push(nal(VvcNaluType::EobNut, &[]));
    let mut splitter = crate::access::VvcAccessUnitSplitter::default();
    let raw = units
        .iter()
        .enumerate()
        .find_map(|(i, n)| splitter.push(n.clone(), i).unwrap())
        .unwrap();
    let aus = layered::projected(units);
    for pu in aus[0].pictures() {
        let layer = pu.layer_id();
        assert_eq!(raw.annotated_regions_update(layer), Some((7, 5)));
        assert_eq!(
            pu.annotated_regions_update(),
            aus[0].annotated_regions_update(layer)
        );
        let (index, offset) = pu.annotated_regions_update().unwrap();
        assert_eq!(offset, 5);
        assert_eq!(aus[0].units()[index].0, raw.units()[7].0);
        if layer != VvcLayerId::BASE {
            assert!(index < pu.unit_range().start);
        }
    }
    let mut order = VvcLayeredOutputOrder::default();
    let mut events = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        for pu in order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap() {
            events.extend(pu.batch.annotated_regions);
        }
    }
    assert!(events.iter().map(|e| e.id).eq(0..6));
    assert!(events.iter().map(|e| e.source.id).eq([0, 1, 2, 3, 2, 3]));
    for (i, e) in events.iter().enumerate() {
        let table = applied(e);
        let lower = i % 2 == 0;
        let expected = if lower && i >= 2 { 2 } else { i % 2 };
        assert_eq!(table.labels[&3].message.id, expected);
        let origin = table
            .object(1)
            .unwrap()
            .bounding_box
            .map(|(_, s)| s.message.id);
        assert_eq!(origin, (lower || i < 2).then_some(i % 2));
        if i >= 4 {
            assert!(Arc::ptr_eq(table, applied(&events[i - 2])));
        }
    }
}

#[test]
fn omitted_nested_box_still_constrains_the_following_smaller_picture() {
    // Identical direct and nested updates in the same NAL after the
    // message limit. The first whole-picture source is the nested one.
    let mut omitted = [42, 1, 55].repeat(4096);
    omitted.extend([133, 1 + LARGE.len() as u8, 0x30]);
    omitted.extend(LARGE);
    omitted.extend(LARGE);
    let aus = stream(RPR, &[&omitted], true);
    let (nal, offset) = aus[0].annotated_regions_update().unwrap();
    assert_eq!(offset, 4096 * 3 + 5);
    let mut order = VvcOutputOrder::default();
    order.observe(&aus[0], 93).unwrap();
    let mut at = None;
    let result = order.observe_tracked(&aus[1], 94, |id, signal| at = Some((id, signal)));
    assert!(result.is_err());
    assert_eq!(at, Some((93, VvcOrderSignal::AnnotatedRegions(nal))));
}

#[test]
fn omitted_identities_keep_sharing_and_sources_without_promoting_subpicture_updates() {
    let mut omitted = [42, 1, 55].repeat(4096);
    let mut nested = vec![133, 1 + FIRST.len() as u8, 0x30];
    nested.extend(FIRST);
    omitted.extend(nested);
    let aus = stream(
        VVENC_B,
        &[&[], CANCEL, RESTORE, &omitted, &[], &[], FIRST],
        true,
    );
    assert_eq!(aus[3].annotated_regions_update().unwrap().1, 4096 * 3 + 5);
    let signals = aus[3].output_signals();
    let Some((
        _,
        _,
        Some(codec_h26x::VvcAnnotatedRegionsRef::Summary {
            changes: Some(changes),
            ..
        }),
    )) = signals.regions
    else {
        panic!("missing numeric AR changes")
    };
    let owners = Arc::strong_count(changes);
    let queued = crate::output::regions::Queued::capture(signals);
    assert_eq!(Arc::strong_count(changes), owners + 1);
    drop(queued);
    assert_eq!(Arc::strong_count(changes), owners);
    let events = release(&aus);
    let first = applied(&events[0]);
    assert_eq!(first.labels[&3].update, 2);
    assert_eq!(first.labels[&3].message, events[0].source);
    assert_eq!(first.labels[&255].update, 1);
    assert!(first.object(1).unwrap().bounding_box.is_some());
    // RESTORE updates the tracking source at POC 1, keeping the old
    // box and label. POC 2 inherits that entire snapshot.
    assert_eq!(
        applied(&events[1]).object(1).unwrap().bounding_box,
        first.object(1).unwrap().bounding_box
    );
    assert!(Arc::ptr_eq(applied(&events[1]), applied(&events[2])));
    assert_eq!(events[3].state, VvcRegionsState::Cancelled);
    assert_eq!(applied(&events[4]).labels[&3].message.id, 6);
    assert_eq!(Arc::strong_count(changes), owners);
    let mut multi = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
    // A single subpicture ID does not establish whole-picture coverage.
    multi.insert(2, prefix(0, vec![133, 5, 0x5a, 0xe0, 202, 1, 1]));
    multi.push(nal(VvcNaluType::EobNut, &[]));
    let aus = assemble(multi);
    assert_eq!(aus[0].annotated_regions_update(), None);
    let events = release(&aus);
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|e| e.state == VvcRegionsState::Unknown));
    assert_eq!(
        events[1].source,
        VvcSeiSource {
            id: 0,
            nal: 2,
            rbsp_offset: 6
        }
    );
}

#[test]
fn pending_ols_handoff_honours_discard_and_clears_prior_cvs() {
    let mut units = nals(GROUPED);
    units.insert(6, prefix(0, FIRST.to_vec()));
    // SDI associates an auxiliary layer only in this old CVS. Rebuilding
    // those bindings on selection must not move AR to a different layer.
    units.insert(6, prefix(0, vec![208, 6, 5, 0, 0, 0x10, 0x30, 0]));
    let aus = layered::projected(units);
    assert!(aus[0].sdi_update().is_some());
    let mut old = VvcLayeredOutputOrder::default();
    for (i, au) in aus.iter().enumerate() {
        let batches = old.observe_au(au, &[i * 2, i * 2 + 1]).unwrap();
        assert!(
            batches
                .iter()
                .all(|pu| pu.batch.annotated_regions.is_empty())
        );
    }
    for discard in [false, true] {
        let mut first = nals(&VTM[..306]);
        if discard {
            first[5] = edit(&first[5], |idr| idr[2] |= 0x08);
        }
        first.insert(5, prefix(0, RESTORE.to_vec()));
        let mut order = VvcOutputOrder::from_pending_output(old.clone().into_pending_output());
        let events = order
            .observe(&assemble(first)[0], 6)
            .unwrap()
            .annotated_regions;
        if discard {
            assert!(events.iter().map(|e| e.id).eq([6]));
        } else {
            assert!(events.iter().map(|e| e.id).eq([0, 2, 4, 6]));
            assert_eq!(events[2].source.id, 0);
        }
        let fresh = applied(events.last().unwrap());
        assert!(fresh.labels.is_empty());
        assert_eq!(fresh.object(1).unwrap().bounding_box, None);
    }
}

#[test]
fn a_layer_only_restart_keeps_annotations_and_a_hidden_cancel_has_no_output() {
    let aus = stream(VTM, &[FIRST, CANCEL, RESTORE], false);
    let mut dpb = Dpb::default();
    let mut events = Vec::new();
    for (id, au) in aus[..3].iter().enumerate() {
        let mut pic = picture(id as i32);
        pic.output = id != 1;
        if id == 2 {
            dpb.start_layer(pic.layer).unwrap();
            pic.clvss = true;
            pic.limits.reorder = 0;
        }
        let mut batch = VvcOutputBatch::new(&pic, 1);
        dpb.store(
            &pic,
            id,
            &mut batch,
            Default::default(),
            au.output_signals(),
        )
        .unwrap();
        events.extend(batch.annotated_regions);
    }
    assert!(events.iter().map(|e| e.id).eq([0, 2]));
    let obj = applied(&events[1]).object(1).unwrap();
    assert_eq!(obj.source.message.id, 2);
    assert_eq!(obj.bounding_box.unwrap().1.message.id, 0);
    assert_eq!(obj.label.unwrap().1.message.id, 0);
}

#[test]
fn all_layer_histories_reuse_slots_and_retire_at_cvs_end() {
    use crate::{
        access::OutputSignals,
        output::regions::{Histories, Queued},
    };
    use codec_h26x::{
        VvcAnnotatedRegions, VvcAnnotatedRegionsRef, VvcRegionBoxUpdate, VvcRegionLabel,
        VvcRegionLabels, VvcRegionObject, VvcRegionUpdate,
    };
    // Legal 255-entry messages. Shift the range by one to populate
    // the last slot, then overwrite 254 slots repeatedly.
    let delta = |first: u8| {
        let ids = first..=first + 254;
        VvcAnnotatedRegions {
            ar_not_optimized_for_viewing_flag: false,
            ar_true_motion_flag: false,
            ar_occluded_object_flag: false,
            ar_partial_object_flag_present_flag: false,
            ar_object_confidence_length_minus1: None,
            labels: Some(VvcRegionLabels {
                ar_object_label_language: None,
                updates: ids
                    .clone()
                    .map(|id| VvcRegionLabel {
                        ar_label_idx: id,
                        ar_label: Some("".into()),
                    })
                    .collect(),
            }),
            objects: ids
                .map(|id| VvcRegionObject {
                    ar_object_idx: id,
                    update: Some(VvcRegionUpdate {
                        ar_object_label_idx: Some(id),
                        bounding_box: VvcRegionBoxUpdate::Inherit,
                    }),
                })
                .collect(),
        }
    };
    let changes = [delta(0), delta(1)];
    let mut history = Histories::default();
    let mut events = Vec::new();
    for id in 0..4 {
        let input = OutputSignals {
            regions: Some((7, 2, Some(VvcAnnotatedRegionsRef::Detail(&changes[id % 2])))),
            ..Default::default()
        };
        events.clear();
        for layer in 0..=VvcLayerId::MAX_ASSIGNED {
            history
                .release(
                    VvcLayerId::try_from(layer).unwrap(),
                    id,
                    Queued::capture(input),
                    &mut events,
                )
                .unwrap();
            let table = applied(events.last().unwrap());
            let n = if id == 0 { 255 } else { 256 };
            assert_eq!(table.labels.len(), n);
            assert_eq!(table.objects().count(), n);
            assert_eq!(table.labels[&123].message.id, id);
        }
    }
    let snapshot = Arc::downgrade(applied(&events[0]));
    events.clear();
    assert!(snapshot.upgrade().is_some());
    history.clear();
    assert!(snapshot.upgrade().is_none());
}
