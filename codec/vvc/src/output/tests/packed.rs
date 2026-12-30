//! H.274 §§8.1 and 8.39.2. Use the actual output and CLVS boundaries.
use super::{drap::prefix, stream_with_updates as stream, *};
use crate::access::{VvcExtractionSource, VvcLayeredAccessUnit};
use VvcDisplayState::{Cancelled, Signalled, Unknown};

const TIMING: &[u8] = include_bytes!("../../../tests/vtm-shutter-timing.vvc");
const GROUPED: &[u8] = include_bytes!("../../../tests/vtm-grouped.vvc");
const RPR: &[u8] = include_bytes!("../../../tests/vtm-rpr-p.vvc");
// Whole-layer regions, layer identifiers [0], [1] and [0,1].
const BASE: &[u8] = &[226, 3, 112, 1, 224];
const HIGH: &[u8] = &[226, 3, 112, 1, 88];
const BOTH: &[u8] = &[226, 3, 84, 0, 117];
const ONCE: &[u8] = &[226, 3, 20, 0, 117];
const CANCEL: &[u8] = &[226, 1, 0xc0];

type Event = VvcDisplayOutput<usize, VvcPackedRegionsSummary>;

fn events(aus: &[VvcAccessUnit]) -> Vec<Event> {
    let mut order = VvcOutputOrder::default();
    let mut out = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        out.extend(order.observe(au, i).unwrap().packed_regions);
    }
    for event in &out {
        let s = event.source;
        assert_eq!(
            aus[s.id].packed_regions_update(),
            Some((s.nal, s.rbsp_offset))
        );
    }
    out
}

#[test]
fn packed_regions_delayed_activation_transient_replacement_and_cancellation() {
    let delayed = events(&stream(TIMING, &[&[], &[], BASE], true));
    assert_eq!(
        delayed
            .iter()
            .map(|e| (e.id, e.source.id))
            .collect::<Vec<_>>(),
        [(2, 2), (1, 2)]
    );
    for (msg, cancelled) in [(CANCEL, true), (&[226, 3, 48, 1, 224][..], false)] {
        let out = events(&stream(TIMING, &[BASE, &[], msg], true));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].id, 0);
        assert_eq!(out[1].id, 2);
        assert_eq!(out[1].source.id, 2);
        assert_eq!(out[1].state == Cancelled, cancelled);
        if !cancelled {
            assert!(matches!(out[1].state, Signalled(v) if !v.persistent));
        }
    }
}

#[test]
fn packed_regions_cropped_size_is_checked_when_inherited_and_diagnoses_old_source() {
    // Source (0,0) size 128x32 fits only the large pictures (192,96,192).
    let rect = &[226, 12, 96, 58, 0, 254, 0, 63, 0, 0, 127, 31, 0, 0];
    let aus = stream(RPR, &[rect], true);
    let expected = aus[0].packed_regions_update().unwrap().0;
    let mut order = VvcOutputOrder::default();
    let mut at = None;
    assert!(aus.iter().enumerate().any(|(i, au)| {
        order
            .observe_tracked(au, i, |id, s| at = Some((id, s)))
            .is_err()
    }));
    assert_eq!(at, Some((0, VvcOrderSignal::PackedRegions(expected))));
    for (i, au) in stream(RPR, &[rect, CANCEL], true).iter().enumerate() {
        order.observe(au, i).unwrap();
    }
}

#[test]
fn packed_regions_partial_update_keeps_the_original_omitted_source() {
    let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
    let mut body = [42, 1, 0x55].repeat(4096);
    let offset = body.len() as u32 + 6;
    body.extend([133, 7, 0x5a, 0xe0]);
    body.extend(BASE);
    units.insert(2, prefix(0, body));
    units.push(nal(VvcNaluType::EobNut, &[]));
    let out = events(&assemble(units));
    assert_eq!(out.len(), 2);
    for e in out {
        assert_eq!(e.state, Unknown);
        assert_eq!(
            (e.source.id, e.source.nal, e.source.rbsp_offset),
            (0, 2, offset)
        );
    }
}

#[test]
fn packed_regions_prior_pictures_follow_the_actual_discard_decision() {
    for discard in [false, true] {
        let mut units = reordered();
        units.insert(units.len() - 1, prefix(0, BASE.to_vec()));
        units.push(nal(VvcNaluType::EosNut, &[]));
        let mut next = nals(&VTM[..306]);
        if discard {
            next[5] = edit(&next[5], |idr| idr[2] |= 0x08);
        }
        units.extend(next);
        let out = events(&assemble(units));
        assert_eq!(out.len(), if discard { 1 } else { 2 });
        assert_eq!((out[0].id, out[0].source.id), (2, 2));
        if !discard {
            assert_eq!((out[1].id, out[1].source.id), (1, 2));
        }
    }
}

fn grouped(updates: [&[u8]; 6]) -> Vec<VvcLayeredAccessUnit<VvcExtractionSource<usize>>> {
    let mut units = nals(GROUPED);
    for (at, body) in [6, 11, 14, 16, 19, 21].into_iter().zip(updates).rev() {
        if !body.is_empty() {
            let layer = units[at].header().nuh_layer_id.get();
            units.insert(at, prefix(layer, body.to_vec()));
        }
    }
    units.push(nal(VvcNaluType::EobNut, &[]));
    layered::projected(units)
}

#[test]
fn packed_regions_layer_and_display_scope_do_not_alias_the_region_sources() {
    let aus = grouped([BOTH, &[], CANCEL, &[], &[], HIGH]);
    let mut order = VvcLayeredOutputOrder::default();
    let mut out = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        for pu in order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap() {
            out.extend(pu.batch.packed_regions);
        }
    }
    assert_eq!(out.iter().map(|e| e.id).collect::<Vec<_>>(), [0, 2, 5]);
    assert!(
        matches!(out[0].state,Signalled(v) if v.carrier.get()==0 && v.associated_layers==3 && v.present_layers==3 && v.region_count==2)
    );
    assert_eq!(out[1].state, Cancelled);
    assert!(
        matches!(out[2].state,Signalled(v) if v.carrier.get()==1 && v.associated_layers==2 && v.present_layers==2 && v.region_count==1)
    );
    for event in out {
        let s = event.source;
        assert_eq!(
            aus[s.id / 2]
                .pictures()
                .nth(s.id % 2)
                .unwrap()
                .packed_regions_update(),
            Some((s.nal, s.rbsp_offset))
        );
    }
}

#[test]
fn packed_regions_distinct_carrier_cancellations_survive_same_target_repetition() {
    let both_targets = [133, 4, 0x30, 226, 1, 0xc0];
    // The lower PU's nested cancellation also applies to the upper target.
    // Only the separate cancellation in the upper PU can terminate its
    // earlier layer-list constraint.
    for (extra, valid) in [(&[][..], false), (CANCEL, true)] {
        let aus = grouped([&[], HIGH, &both_targets, extra, BOTH, &[]]);
        let mut order = VvcLayeredOutputOrder::default();
        for (i, au) in aus.iter().enumerate() {
            let result = order.observe_au(au, &[2 * i, 2 * i + 1]);
            assert_eq!(result.is_ok(), i < 2 || valid, "{result:?}");
        }
    }
}

#[test]
fn packed_regions_check_the_carrier_even_when_the_nested_target_is_absent() {
    // Layer 1 carries a PRI for [1] inside a nesting message targeting
    // just layer 0. No layer 1 display update can establish this rule.
    for sparse in [false, true] {
        let mut units = nals(GROUPED);
        units.insert(21, prefix(0, [vec![133, 6, 0x18], HIGH.to_vec()].concat()));
        if sparse {
            units.drain(19..21);
        }
        units.insert(6, prefix(0, BOTH.to_vec()));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let aus = layered::projected(units);
        let carrier = aus[2].pictures().last().unwrap();
        assert_eq!(carrier.layer_id().get(), 1);
        assert_eq!(carrier.packed_regions_update(), None);
        let (nal, offset) = carrier.packed_regions_carrier().unwrap();
        assert_eq!(offset, 5);
        let mut order = VvcLayeredOutputOrder::default();
        let mut at = None;
        for (i, au) in aus.iter().enumerate() {
            let ids = [2 * i, 2 * i + 1];
            let result = order
                .observe_au_tracked(au, &ids[..au.pictures().len()], |id, s| at = Some((id, s)));
            assert_eq!(result.is_err(), i == 2, "{sparse}: {result:?}");
        }
        assert_eq!(
            at,
            Some((
                if sparse { 4 } else { 5 },
                VvcOrderSignal::PackedRegionsList(nal)
            ))
        );
    }
}

#[test]
fn packed_regions_requires_a_strictly_intervening_carrier_cancellation() {
    for middle in [&[][..], ONCE, BOTH] {
        // The cancellation and intersecting list are in different PUs
        // of the same AU. Processing the lower layer first cannot fix it.
        let aus = grouped([BOTH, &[], middle, &[], CANCEL, HIGH]);
        let n = aus[2]
            .pictures()
            .nth(1)
            .unwrap()
            .packed_regions_update()
            .unwrap()
            .0;
        let mut order = VvcLayeredOutputOrder::default();
        let mut at = None;
        for (i, au) in aus.iter().enumerate() {
            let result =
                order.observe_au_tracked(au, &[2 * i, 2 * i + 1], |id, s| at = Some((id, s)));
            assert_eq!(result.is_err(), i == 2);
        }
        assert_eq!(at, Some((5, VvcOrderSignal::PackedRegionsList(n))));
        for (i, au) in grouped([ONCE, &[], &[], HIGH, BASE, &[]])
            .iter()
            .enumerate()
        {
            order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap();
        }
    }
}
