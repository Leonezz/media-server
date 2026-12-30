//! H.274 §8.28.2.2. The VTM source decodes POC 0, 2, 1. The URI and
//! persistent activation are VTM 24.0 fields; no model is fetched.
use super::{drap::prefix, stream_with_updates as stream, *};
use VvcNeuralFilterState::{Activated, Cancelled, Unknown};

const TIMING: &[u8] = include_bytes!("../../../tests/vtm-shutter-timing.vvc");
const BASE:&[u8]=b"\xd2\x39\x00\x01\x11\x40tag:example.org,2026:nn\0urn:example:filter\0\xcb\x6a\xd8\x40\x21\x88\xcc\x01\x00\xe0";
const ACTIVE: &[u8] = &[211, 3, 0x10, 0xc5, 0x10];
const CANCEL: &[u8] = &[211, 1, 0x11];
const UPDATED: &[u8] = &[211, 3, 0x10, 0x85, 0x10];
const ONCE: &[u8] = &[211, 2, 0x10, 0x78];

fn update() -> Vec<u8> {
    let mut data = BASE.to_vec();
    data[4] &= !1;
    data
}

fn events(aus: &[VvcAccessUnit]) -> Vec<VvcNeuralFiltersOutput<usize>> {
    let mut order = VvcOutputOrder::default();
    let mut out = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        out.extend(order.observe(au, i).unwrap().neural_filters);
    }
    for event in &out {
        assert_eq!(event.len(), event.entries().count());
        for entry in event.entries() {
            assert_eq!(event.get(entry.target_id), Some(entry));
            let s = entry.source;
            assert!(
                aus[s.id]
                    .neural_updates()
                    .any(|u| (u.nal, u.rbsp_offset) == (s.nal, s.rbsp_offset))
            );
        }
    }
    out
}

#[test]
fn neural_activation_replaces_in_output_order_and_retains_the_actual_sources() {
    let keep = [BASE, ACTIVE].concat();
    let aus = stream(TIMING, &[&keep], true);
    let out = events(&aus);
    assert!(out.iter().map(|s| s.id).eq([0, 2, 1]));
    let declaration = aus[0].neural_updates().next().unwrap();
    let base = VvcSeiSource {
        id: 0,
        nal: declaration.nal,
        rbsp_offset: declaration.rbsp_offset,
    };
    for event in &out {
        let item = event.get(7).unwrap();
        assert_eq!(
            item.state,
            Activated {
                persistent: true,
                base,
                update: None
            }
        );
        assert_eq!(item.source.id, 0);
        assert_eq!(
            item.source.rbsp_offset,
            base.rbsp_offset + BASE.len() as u32
        );
        assert_eq!(event.additional_bytes(Some(&out[0])), 0);
    }
    for last in [CANCEL, ONCE] {
        let out = events(&stream(TIMING, &[&keep, &[], last], true));
        assert!(out.iter().map(|e| e.id).eq([0, 2]));
        let current = out[1].get(7).unwrap();
        assert_eq!(current.source.id, 2);
        assert_eq!(
            current.state,
            if last == CANCEL {
                Cancelled
            } else {
                Activated {
                    persistent: false,
                    base,
                    update: None,
                }
            }
        );
    }
    let out = events(&stream(TIMING, &[&keep, ACTIVE, CANCEL], true));
    assert!(
        out.iter()
            .map(|e| e.get(7).unwrap().source.id)
            .eq([0, 2, 1])
    );
}

fn conflict(aus: &[VvcAccessUnit], expected: usize) {
    let mut order = VvcOutputOrder::default();
    let mut failure = None;
    for (id, au) in aus.iter().enumerate() {
        if order
            .observe_tracked(au, id, |key, signal| failure = Some((key, signal)))
            .is_err()
        {
            break;
        }
    }
    let u = aus[expected].neural_updates().last().unwrap();
    assert_eq!(
        failure,
        Some((
            expected,
            VvcOrderSignal::NeuralFilter {
                nal: u.nal,
                rbsp_offset: u.rbsp_offset
            }
        ))
    );
    for (id, au) in stream(TIMING, &[], true).iter().enumerate() {
        assert!(order.observe(au, id).unwrap().neural_filters.is_empty());
    }
}

#[test]
fn neural_superseded_targets_blame_the_original_activation_and_reset() {
    let change = update();
    let pair = [BASE, &change].concat();
    let activated = [&pair[..], UPDATED].concat();
    // Already output, or still waiting behind the new update in the DPB.
    conflict(&stream(TIMING, &[&activated, &[], &change], true), 0);
    conflict(&stream(TIMING, &[&pair, UPDATED, &change], true), 1);
    // A decoded base or update with a later POC does not yet apply.
    conflict(&stream(TIMING, &[&[], BASE, ACTIVE], true), 2);
    conflict(&stream(TIMING, &[BASE, &change, UPDATED], true), 2);
    // A cancellation or replacement at the boundary ends the previous claim.
    for next in [CANCEL, ACTIVE, UPDATED] {
        let replace = [&change[..], next].concat();
        let out = events(&stream(TIMING, &[&activated, &[], &replace], true));
        assert_eq!(out[1].get(7).unwrap().source.id, 2);
    }
    // An update that precedes the selected one in decoding order cannot
    // supersede it merely by being released later.
    let last = [&change[..], UPDATED].concat();
    let out = events(&stream(TIMING, &[BASE, &change, &last], true));
    assert!(out.iter().map(|e| e.id).eq([2, 1]));
    for event in out {
        let Activated {
            base,
            update: Some(source),
            ..
        } = event.get(7).unwrap().state
        else {
            panic!()
        };
        assert_eq!((base.id, source.id), (0, 2));
    }
}

#[test]
fn neural_nested_partial_coverage_and_non_output_layers_keep_separate_identity() {
    let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
    let mut partial = [42, 1, 69].repeat(4096);
    partial.extend(BASE);
    partial.extend([133, (ACTIVE.len() + 2) as u8, 0x5a, 0xe0]);
    partial.extend(ACTIVE);
    units.insert(2, prefix(0, partial));
    units.push(nal(VvcNaluType::EobNut, &[]));
    let out = events(&assemble(units));
    assert_eq!(out[0].get(7).unwrap().state, Unknown);

    let mut units = nals(include_bytes!("../../../tests/vtm-ilrp.vvc"));
    units.insert(11, prefix(1, ACTIVE.to_vec()));
    units.insert(
        6,
        prefix(
            0,
            [&[133, (BASE.len() + 1) as u8, 0x30][..], BASE, CANCEL].concat(),
        ),
    );
    units.push(nal(VvcNaluType::EobNut, &[]));
    let aus = layered::projected(units);
    let mut order = VvcLayeredOutputOrder::default();
    let mut out = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        for pu in order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap() {
            out.extend(pu.batch.neural_filters);
        }
    }
    assert!(out.iter().map(|s| s.id).eq([1, 3, 5]));
    let selected = aus[0].pictures().nth(1).unwrap();
    let mut updates = selected.neural_updates();
    let declaration = updates.next().unwrap();
    let activation = updates.next().unwrap();
    let resolve = |u: crate::access::VvcNeuralUpdate| VvcSeiSource {
        id: 1,
        nal: u.nal,
        rbsp_offset: u.rbsp_offset,
    };
    for e in out {
        let item = e.get(7).unwrap();
        assert_eq!(item.source, resolve(activation));
        assert_eq!(
            item.state,
            Activated {
                persistent: true,
                base: resolve(declaration),
                update: None
            }
        );
    }
}

#[test]
fn neural_no_early_conflict_for_an_activation_that_is_discarded() {
    let change = update();
    let pair = [BASE, &change].concat();
    let aus = stream(TIMING, &[&pair, UPDATED, &change], false);
    // POC 2 had bound the first update at decode time. A later decoded
    // update at POC 1 leaves it pending with a violation, until a CVSS
    // decides whether it is actually output.
    let mut dpb = Dpb::default();
    let mut trigger = VvcOutputBatch::new(&picture(3), 1);
    for (id, au) in aus.iter().enumerate() {
        let pic = picture([0, 2, 1][id]);
        dpb.store(
            &pic,
            id,
            &mut trigger,
            Default::default(),
            au.output_signals(),
        )
        .unwrap();
    }
    assert!(trigger.neural_filters.is_empty());
    assert!(matches!(
        dpb.clone().start_sequence(false, &mut trigger),
        Err(OutputError::Signal { id: 1, .. })
    ));
    dpb.start_sequence(true, &mut trigger).unwrap();
    assert_eq!(trigger.discarded, [1]);
    let mut pic = picture(0);
    pic.limits.reorder = 0;
    dpb.store(
        &pic,
        3,
        &mut trigger,
        Default::default(),
        Default::default(),
    )
    .unwrap();
    assert!(trigger.neural_filters.is_empty());
}

#[test]
fn neural_abandoned_slots_and_hidden_pictures_do_not_leak_activations() {
    let keep = [BASE, ACTIVE].concat();
    let aus = stream(TIMING, &[&keep, CANCEL, ACTIVE], false);
    let mut dpb = Dpb::default();
    let mut output = VvcOutputBatch::new(&picture(3), 1);
    for (id, au) in aus.iter().enumerate() {
        let mut pic = picture(id as i32);
        pic.limits.reorder = 0;
        pic.output = id != 0;
        dpb.store(
            &pic,
            id,
            &mut output,
            Default::default(),
            au.output_signals(),
        )
        .unwrap();
    }
    assert_eq!(output.neural_filters.len(), 2);
    assert_eq!(output.neural_filters[0].get(7).unwrap().state, Cancelled);
    assert_eq!(output.neural_filters[1].get(7).unwrap().state, Unknown);

    for discard in [false, true] {
        let mut units = reordered();
        units.insert(5, prefix(0, keep.clone()));
        units.push(nal(VvcNaluType::EosNut, &[]));
        let mut next = nals(&VTM[..306]);
        if discard {
            next[5] = edit(&next[5], |idr| idr[2] |= 8);
        }
        units.extend(next);
        units.push(nal(VvcNaluType::EobNut, &[]));
        let out = events(&assemble(units));
        let expected: &[usize] = if discard { &[0, 2] } else { &[0, 2, 1] };
        assert!(out.iter().map(|e| e.id).eq(expected.iter().copied()));
        assert!(out.iter().all(|e| e.get(7).unwrap().source.id == 0));
    }
}

#[test]
fn neural_late_update_cannot_retroactively_supply_the_pre_vcl_target() {
    let mut units = nals(TIMING);
    let indices: Vec<_> = units
        .iter()
        .enumerate()
        .filter_map(|(i, n)| n.header().nal_unit_type.is_vcl().then_some(i))
        .collect();
    let mut h = units[indices[2]].header();
    h.nal_unit_type = VvcNaluType::PrefixSeiNut;
    units.insert(
        indices[2],
        VvcNalUnit::try_new(h, prefix(0, UPDATED.to_vec()).payload().clone()).unwrap(),
    );
    let mut h = units[indices[1]].header();
    h.nal_unit_type = VvcNaluType::SuffixSeiNut;
    let payload = prefix(0, [&update()[..], UPDATED].concat());
    units.insert(
        indices[1] + 1,
        VvcNalUnit::try_new(h, payload.payload().clone()).unwrap(),
    );
    units.insert(indices[0], prefix(0, BASE.to_vec()));
    units.push(nal(VvcNaluType::EobNut, &[]));
    let aus = assemble(units);
    assert!(!aus[1].neural_updates().last().unwrap().target_known);
    // The subsequent picture has a known decoding-order target, but its
    // output POC is before that target. It must be diagnosed at its own 211.
    assert!(aus[2].neural_updates().next().unwrap().target_known);
    conflict(&aus, 2);
}
