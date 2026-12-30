//! H.274 §8.15. VTM 24.0 payloads from the 128×96 timing fixture
//! with ERP, GCMP, sphere rotation, RWP, frame packing and viewport
//! enabled in separate encodes. Bytes precede emulation prevention.
use super::{drap::prefix, *};
use VvcDisplayState::{Cancelled, Signalled, Unknown};
use codec_h26x::VvcOmniViewportId;
use std::sync::Arc;

const TIMING: &[u8] = include_bytes!("../../../tests/vtm-shutter-timing.vvc");
const GROUPED: &[u8] = include_bytes!("../../../tests/vtm-grouped.vvc");
const ERP: &[u8] = &[150, 1, 68];
const GUARD: &[u8] = &[150, 3, 97, 2, 4];
const CUBE: &[u8] = &[153, 5, 81, 64, 65, 132, 66];
const ROT: &[u8] = &[154, 13, 64, 0, 1, 0, 0, 255, 255, 0, 0, 0, 2, 0, 0];
const VIEW: &[u8] = &[
    156, 42, 0, 81, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 90, 0, 0, 0, 45, 0, 0, 0, 1, 0, 0, 255,
    255, 0, 0, 255, 255, 0, 0, 0, 180, 0, 0, 0, 90, 0, 0,
];
const SIDE: &[u8] = &[45, 6, 129, 129, 0, 0, 0, 2];
const TOP: &[u8] = &[45, 6, 130, 1, 0, 0, 0, 2];
const SIDE_REGIONS: &[u8] = &[
    155, 45, 96, 1, 0, 0, 0, 128, 0, 0, 0, 96, 0, 128, 0, 96, 1, 0, 0, 0, 64, 0, 0, 0, 96, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 60, 0, 92, 0, 2, 0, 2, 2, 2, 2, 2, 146, 72,
];
const TOP_REGIONS: &[u8] = &[
    155, 45, 96, 1, 0, 0, 0, 128, 0, 0, 0, 96, 0, 128, 0, 96, 1, 0, 0, 0, 128, 0, 0, 0, 48, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 124, 0, 44, 0, 2, 0, 2, 2, 2, 2, 2, 146, 72,
];

const END_FP: &[u8] = &[45, 1, 0x54];
const END_ERP: &[u8] = &[150, 1, 0xc0];
const END_REGIONS: &[u8] = &[155, 1, 0xc0];

type Event = VvcOmnidirectionalOutput<usize>;

fn release(aus: &[VvcAccessUnit]) -> Vec<Event> {
    let mut order = VvcOutputOrder::default();
    let mut out = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        out.extend(order.observe(au, i).unwrap().omnidirectional);
    }
    for e in &out {
        let at = |s: VvcSeiSource<usize>, f: fn(crate::access::VvcOmnidirectionalSources) -> _| {
            assert_eq!(f(aus[s.id].omnidirectional()), Some((s.nal, s.rbsp_offset)));
        };
        if let Some(v) = &e.equirectangular_projection {
            at(v.source, |s| s.equirectangular_projection);
        }
        if let Some(v) = &e.generalized_cubemap_projection {
            at(v.source, |s| s.generalized_cubemap_projection);
        }
        if let Some(v) = &e.sphere_rotation {
            at(v.source, |s| s.sphere_rotation);
        }
        if let Some(v) = &e.regionwise_packing {
            at(v.source, |s| s.regionwise_packing);
        }
        if let Some(v) = &e.omni_viewport {
            at(v.source, |s| s.omni_viewport);
        }
    }
    out
}

fn events(updates: &[&[u8]]) -> Vec<Event> {
    release(&stream_with_updates(TIMING, updates, true))
}

#[test]
fn dependent_messages_can_precede_projection_and_retain_their_original_sources() {
    for projection in [CUBE, GUARD] {
        let initial = [ROT, VIEW, projection].concat();
        let out = events(&[&initial]);
        assert!(out.iter().map(|e| e.id).eq([0, 2, 1]));
        for e in &out {
            let r = e.sphere_rotation.unwrap();
            assert!(matches!(r.state, Signalled(_)));
            assert_eq!((r.id, r.source.id, r.source.rbsp_offset), (e.id, 0, 2));
            let v = e.omni_viewport.as_ref().unwrap();
            let Signalled(view) = &v.state else { panic!() };
            assert_eq!(view.omni_viewport_id, VvcOmniViewportId::MostViewed);
            assert_eq!(view.viewports.len(), 2);
            assert_eq!(v.source.rbsp_offset, 17);
            assert_eq!(
                e.generalized_cubemap_projection.is_some(),
                projection == CUBE
            );
            assert_eq!(e.equirectangular_projection.is_some(), projection == GUARD);
        }
        let view = |i: usize| match &out[i].omni_viewport.as_ref().unwrap().state {
            Signalled(v) => v,
            _ => panic!(),
        };
        assert!(Arc::ptr_eq(view(0), view(2)));
    }
    assert!(events(&[&[ROT, VIEW, SIDE_REGIONS].concat()]).is_empty());
}

#[test]
fn viewport_purpose_is_not_a_second_persistence_slot() {
    let mut once = VIEW.to_vec();
    once[3] = 1; // director, single picture, two regions
    let start = [ERP, VIEW].concat();
    let out = events(&[&start, &[], &once]);
    let v = out[1].omni_viewport.as_ref().unwrap();
    assert_eq!(v.source.id, 2);
    assert!(matches!(&v.state,Signalled(p) if p.omni_viewport_id==VvcOmniViewportId::DirectorsCut));
    assert_eq!(out[2].omni_viewport, None);
    let cancel = &[156, 2, 0, 0x30][..];
    let reserved = &[156, 2, 128, 0x30][..];
    let out = events(&[&start, cancel, reserved]);
    assert_eq!(out[1].omni_viewport.as_ref().unwrap().source.id, 0);
    assert_eq!(out[2].omni_viewport.as_ref().unwrap().state, Cancelled);
    let out = events(&[&start, &[], &[END_ERP, cancel].concat()]);
    assert_eq!(out[1].equirectangular_projection.unwrap().state, Cancelled);
    assert_eq!(out[1].omni_viewport.as_ref().unwrap().state, Cancelled);
    assert_eq!(out.len(), 2);
}

#[test]
fn the_active_arrangement_uses_raw_grid_positions_and_not_the_derived_default() {
    let mut spatial = SIDE.to_vec();
    spatial[4] = 0x20; // reserved field views
    for fp in [spatial.as_slice(), &[45, 4, 0x82, 0x81, 0xa0, 2]] {
        assert_eq!(events(&[&[fp, ERP].concat()]).len(), 3);
    }
    spatial[4] = 0x80; // real spatial flip
    assert!(events(&[&[spatial.as_slice(), ERP].concat()]).is_empty());
    let mut odd = SIDE.to_vec();
    odd[5] = 0x48;
    let start = [odd.as_slice(), ERP, VIEW].concat();
    assert!(events(&[&start, END_FP]).is_empty());
    let out = events(&[&[SIDE, ERP, ROT].concat(), END_FP, &odd]);
    assert!(out.iter().map(|e| e.id).eq([0, 1]));
    assert_eq!(out[1].sphere_rotation.unwrap().source.id, 0);
}

fn conflict(aus: &[VvcAccessUnit], source_id: usize) {
    let mut order = VvcOutputOrder::default();
    let mut got = None;
    let original = aus[source_id].omnidirectional().regionwise_packing.unwrap();
    for (i, au) in aus.iter().enumerate() {
        if order
            .observe_tracked(au, i, |id, s| got = Some((id, s)))
            .is_err()
        {
            assert_eq!(
                got,
                Some((
                    source_id,
                    VvcOrderSignal::Omnidirectional(
                        original.0,
                        codec_h26x::VvcOmnidirectionalKind::RegionWisePacking
                    )
                ))
            );
            assert_eq!(order.retained_references().count(), 0);
            let ok = stream_with_updates(TIMING, &[ERP], true);
            let mut events = Vec::new();
            for (j, next) in ok.iter().enumerate() {
                events.extend(order.observe(next, j + 10).unwrap().omnidirectional);
            }
            assert_eq!(events.len(), 3);
            assert!(events.iter().all(|e| e.regionwise_packing.is_none()));
            return;
        }
    }
    panic!("expected a conflicting RWP declaration")
}

#[test]
fn mirrored_constituents_test_both_axes_including_replicated_edge_guards() {
    for (arrangement, regions, opposite, dimension, guard) in [
        (SIDE, SIDE_REGIONS, TOP, 34, 42),
        (TOP, TOP_REGIONS, SIDE, 36, 44),
    ] {
        let start = [arrangement, ERP, regions].concat();
        let out = events(&[&start]);
        assert_eq!(out.len(), 3);
        assert!(
            out.iter()
                .all(|e| e.regionwise_packing.as_ref().unwrap().source.id == 0)
        );
        for next in [END_FP, opposite, &[45, 4, 0x82, 0x81, 0, 2]] {
            conflict(&stream_with_updates(TIMING, &[&start, &[], next], true), 0);
        }
        let end = [END_FP, END_REGIONS].concat();
        let out = events(&[&start, &[], &end]);
        assert_eq!(out[1].regionwise_packing.as_ref().unwrap().state, Cancelled);
        assert_eq!(out[2].regionwise_packing, None);
        // A 60×44 coded core and 2 samples on every side exactly
        // touch the replica in either orientation. Increasing one
        // guard collides only in the selected direction.
        let mut touch = SIDE_REGIONS.to_vec();
        touch[24] = 48;
        touch[36] = 44;
        let make = |a: &[u8], r: &[u8]| [a, ERP, r].concat();
        for a in [arrangement, opposite] {
            assert_eq!(events(&[&make(a, &touch)]).len(), 3);
        }
        for index in [dimension, guard] {
            let mut over = touch.clone();
            over[index] += if index == guard { 2 } else { 4 };
            let invalid = make(arrangement, &over);
            conflict(&stream_with_updates(TIMING, &[&invalid], true), 0);
            assert_eq!(
                events(&[&make(opposite, &over)])[0]
                    .regionwise_packing
                    .as_ref()
                    .unwrap()
                    .source
                    .id,
                0
            );
        }
        touch[34] += 4;
        touch[36] += 4;
        // Neither spatial arrangement can possibly fit. Rejected at
        // the shared payload parser, before an FP is even known.
        let mut raw = make(arrangement, &touch);
        raw.extend(ROT);
        let out = events(&[&raw]);
        assert!(out[0].regionwise_packing.is_none());
        assert!(out[0].sphere_rotation.is_some());
    }
}

#[test]
fn partial_projection_remains_uncertain_even_after_detail_omission() {
    for whole in [false, true] {
        let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
        let mut raw = [42, 1, 0x55].repeat(4096);
        raw.extend([133, 5, 0x5a, 0xe0]);
        raw.extend(ERP);
        if whole {
            raw.extend(ERP);
        }
        raw.extend(VIEW);
        units.insert(2, prefix(0, raw));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let aus = assemble(units);
        let out = release(&aus);
        assert!(!out.is_empty());
        for e in out {
            let projection = e.equirectangular_projection.unwrap();
            assert_eq!(
                projection.source.rbsp_offset,
                4096 * 3 + if whole { 9 } else { 6 }
            );
            assert_eq!(projection.state == Unknown, !whole);
            let v = e.omni_viewport.unwrap();
            assert_eq!(v.state == Unknown, !whole);
            assert_eq!(v.source.id, 0);
        }
    }
}

#[test]
fn layer_histories_keep_distinct_targets_and_promoted_offsets() {
    use crate::access::{
        VvcAccessUnitSplitter, VvcExtractionSource, VvcLayerSurvey, VvcOperatingPoint,
    };
    let mut units = nals(GROUPED);
    units.insert(16, prefix(1, END_ERP.to_vec()));
    units.insert(6, prefix(0, [&[133, 4, 0x30][..], ERP].concat()));
    let mut first = VvcAccessUnitSplitter::default();
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    for (i, n) in units[..14].iter().cloned().enumerate() {
        assert!(first.push(n, i).unwrap().is_none());
    }
    let source = first.finish().unwrap().unwrap();
    assert_eq!(
        source
            .omnidirectional(VvcLayerId::BASE)
            .equirectangular_projection,
        Some((6, 5))
    );
    let plan = survey
        .select(
            &source,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for (n, t) in plan.extract_au(source.units().to_vec()).unwrap() {
        assert!(reader.push(n, t).unwrap().is_none());
    }
    let au = reader.finish().unwrap().unwrap();
    let first = VvcOutputOrder::default().observe(&au, 42).unwrap();
    let point = first.omnidirectional[0]
        .equirectangular_projection
        .unwrap()
        .source;
    assert_eq!((point.id, point.rbsp_offset), (42, 2));
    let VvcExtractionSource::Promoted(6, origins) = &au.units()[point.nal].1 else {
        panic!()
    };
    assert_eq!(origins.original_byte(point.rbsp_offset), Some(5));
    units.push(nal(VvcNaluType::EobNut, &[]));
    let mut order = VvcLayeredOutputOrder::default();
    let mut all = Vec::new();
    for (i, au) in layered::projected(units).iter().enumerate() {
        for batch in order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap() {
            for e in batch.batch.omnidirectional {
                all.push(e.equirectangular_projection.unwrap());
            }
        }
    }
    assert!(
        all.iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (1, 1), (2, 0), (3, 3), (4, 0)])
    );
    assert_eq!(all.iter().find(|e| e.id == 3).unwrap().state, Cancelled);
}

#[test]
fn only_an_earlier_cubemap_requires_the_exact_rwp_face_layout() {
    let mut turned = CUBE.to_vec();
    turned[3] |= 0x10; // first face rotation 1
    for projection in [ERP, CUBE] {
        let initial = [SIDE, projection, SIDE_REGIONS].concat();
        assert_eq!(
            events(&[&initial])[2]
                .regionwise_packing
                .as_ref()
                .unwrap()
                .source
                .id,
            0
        );
    }
    for terms in [
        [SIDE, turned.as_slice(), SIDE_REGIONS],
        [SIDE, SIDE_REGIONS, GUARD],
    ] {
        conflict(&stream_with_updates(TIMING, &[&terms.concat()], true), 0);
    }
    let back = [SIDE, SIDE_REGIONS, &turned].concat();
    assert_eq!(events(&[&back]).len(), 3);
    let start = [SIDE, CUBE].concat();
    // POC 1 is decoded after POC 2, so it can replace the cube before
    // POC 2 is displayed without preceding its RWP in decoding order.
    let out = events(&[&start, SIDE_REGIONS, &turned]);
    let e = &out[2];
    assert_eq!(
        e.generalized_cubemap_projection.as_ref().unwrap().source.id,
        2
    );
    assert_eq!(e.regionwise_packing.as_ref().unwrap().source.id, 1);
    // In the reverse case, POC 2 introduces an earlier, incompatible
    // cube. Attribute the error to the RWP on the original POC 1.
    conflict(
        &stream_with_updates(TIMING, &[&start, &turned, SIDE_REGIONS], true),
        2,
    );
}

#[test]
fn a_retired_clvs_drains_or_discards_its_own_projection_only() {
    for discard in [false, true] {
        let mut units = reordered();
        units.insert(5, prefix(0, [ERP, VIEW].concat()));
        units.push(nal(VvcNaluType::EosNut, &[]));
        let mut next = nals(&VTM[..306]);
        if discard {
            next[5] = edit(&next[5], |idr| idr[2] |= 8);
        }
        next.insert(5, prefix(0, CUBE.to_vec()));
        units.extend(next);
        units.push(nal(VvcNaluType::EobNut, &[]));
        let out = release(&assemble(units));
        let (last, prior) = out.split_last().unwrap();
        // POC 1 was already bumped before the next IDR. Only POC 2
        // (the second coded picture) remains available for suppression.
        let expected: &[usize] = if discard { &[0, 2] } else { &[0, 2, 1] };
        assert!(prior.iter().map(|e| e.id).eq(expected.iter().copied()));
        assert!(
            prior
                .iter()
                .all(|e| e.omni_viewport.as_ref().unwrap().source.id == 0)
        );
        assert_eq!(last.id, 3);
        assert_eq!(
            last.generalized_cubemap_projection
                .as_ref()
                .unwrap()
                .source
                .id,
            3
        );
        assert!(last.equirectangular_projection.is_none());
        assert!(last.omni_viewport.is_none());
    }
}

#[test]
fn inherited_packed_coordinates_use_each_released_grid_and_the_original_nal() {
    const RPR: &[u8] = include_bytes!("../../../tests/vtm-rpr-p.vvc");
    let source = assemble(nals(RPR));
    assert!(
        source
            .iter()
            .map(|au| au.config().width())
            .eq([192, 96, 192])
    );
    let mut regions = SIDE_REGIONS[..41].to_vec();
    regions[1] = 39;
    regions[2] = 0x40; // no matching, single region without a guard
    regions[12..14].copy_from_slice(&192u16.to_be_bytes());
    regions[14..16].copy_from_slice(&(source[0].config().height() as u16).to_be_bytes());
    regions[16] = 0;
    regions[34] = 60;
    regions[36] = 44;
    regions[38] = 4;
    regions[40] = 2; // 2 luma samples for POC 0 but 1 for POC 1
    let start = [ERP, regions.as_slice()].concat();
    conflict(&stream_with_updates(RPR, &[&start], true), 0);
    let out = release(&stream_with_updates(RPR, &[&start, END_REGIONS], true));
    assert_eq!(out[1].regionwise_packing.as_ref().unwrap().state, Cancelled);
    regions[40] = 4;
    let aligned = [ERP, regions.as_slice()].concat();
    let out = release(&stream_with_updates(RPR, &[&aligned], true));
    assert_eq!(out.len(), 3);
    assert!(
        out.iter()
            .all(|e| e.regionwise_packing.as_ref().unwrap().source.id == 0)
    );
}

#[test]
fn a_hidden_reference_layer_neither_emits_nor_transfers_display_state() {
    let mut units = nals(include_bytes!("../../../tests/vtm-ilrp.vvc"));
    units.insert(6, prefix(0, [&[133, 4, 0x30][..], ERP].concat()));
    units.push(nal(VvcNaluType::EobNut, &[]));
    let mut order = VvcLayeredOutputOrder::default();
    let mut output = Vec::new();
    for (i, au) in layered::projected(units).iter().enumerate() {
        for batch in order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap() {
            output.extend(batch.batch.omnidirectional);
        }
    }
    assert!(output.iter().map(|e| e.id).eq([1, 3, 5]));
    assert!(
        output
            .iter()
            .all(|e| e.equirectangular_projection.unwrap().source.id == 1)
    );
}

#[test]
fn a_partial_cancellation_does_not_depend_on_an_active_projection() {
    let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
    let partial_cancel = &[133, 6, 0x5a, 0xe0, 156, 2, 0, 0x30][..];
    units.insert(6, prefix(0, [END_ERP, partial_cancel].concat()));
    units.insert(2, prefix(0, [ERP, VIEW].concat()));
    units.push(nal(VvcNaluType::EobNut, &[]));
    let aus = assemble(units);
    let out = release(&aus);
    assert_eq!(out.len(), 2);
    assert_eq!(out[1].equirectangular_projection.unwrap().state, Cancelled);
    let v = out[1].omni_viewport.as_ref().unwrap();
    assert_eq!((v.source.id, &v.state), (1, &Unknown));
}
