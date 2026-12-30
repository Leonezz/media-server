//! H.274 §8.26.2. Original VTM 24.0 ID 0 and 23 LUTs before
//! emulation prevention, with persistence enabled on KEEP only.
use super::{drap::prefix, stream_with_updates as stream, *};
use crate::access::{
    VvcAccessUnitSplitter,
    VvcColourTransformState::{Cancelled, Signalled, Unknown},
};
const TIMING: &[u8] = include_bytes!("../../../tests/vtm-shutter-timing.vvc");
const GROUPED: &[u8] = include_bytes!("../../../tests/vtm-grouped.vvc");
const KEEP: &[u8] = &[
    142, 15, 162, 48, 0, 0, 0, 8, 3, 254, 0, 64, 48, 28, 15, 7, 224,
];
const LOCAL: &[u8] = &[
    142, 25, 12, 24, 72, 128, 73, 16, 0, 0, 0, 8, 3, 255, 0, 64, 32, 12, 4, 1, 65, 16, 132, 65, 32,
    80, 24,
];
const CANCEL: &[u8] = &[142, 1, 0xe0];
const RESERVED: &[u8] = &[142, 3, 0, 128, 224]; // ID 256

fn events(aus: &[VvcAccessUnit]) -> Vec<VvcColourTransformsOutput<usize>> {
    let mut order = VvcOutputOrder::default();
    let mut out = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        out.extend(order.observe(au, i).unwrap().colour_transforms);
    }
    for e in &out {
        for update in e.updates() {
            assert!(
                aus[e.declaration_id]
                    .colour_transforms()
                    .any(|v| v == update)
            );
        }
    }
    out
}

#[test]
fn output_replaces_the_group_not_individual_purposes_and_shares_the_persistent_subset() {
    let mut both = [42, 1, 0x59].repeat(4096);
    both.extend(LOCAL);
    both.extend([133, 1 + KEEP.len() as u8, 0x30]);
    both.extend(KEEP);
    both.extend(KEEP);
    let input = stream(TIMING, &[&both, &[], RESERVED], true);
    let released = events(&input);
    assert!(
        released
            .iter()
            .map(|e| (e.id, e.declaration_id, e.updates().len()))
            .eq([(0, 0, 2), (2, 0, 1), (1, 0, 1)])
    );
    let current = released[0].updates().collect::<Vec<_>>();
    assert_eq!(current[0].colour_transform_id, 0);
    assert_eq!(current[0].state, Signalled { persistent: true });
    assert_eq!(current[0].rbsp_offset, 3 * 4096 + LOCAL.len() as u32 + 5);
    assert_eq!(current[1].colour_transform_id, 23);
    assert_eq!(current[1].state, Signalled { persistent: false });
    assert_eq!(current[1].rbsp_offset, 3 * 4096 + 2);
    assert_eq!(current[0].nal, current[1].nal);
    assert_eq!(released[2].updates().next(), Some(current[0]));
    assert_eq!(input[2].colour_transforms().len(), 0);

    for later in [LOCAL, CANCEL, &[CANCEL, LOCAL].concat()] {
        // Decode 0,2,1. Replacement at POC 1 precludes a stale model
        // at the already queued POC 2, even with an unrelated ID.
        let out = events(&stream(TIMING, &[KEEP, &[], later], true));
        assert!(
            out.iter()
                .map(|e| (e.id, e.declaration_id))
                .eq([(0, 0), (2, 2)])
        );
        assert_eq!(
            out[1].updates().any(|v| v.state == Cancelled),
            later != LOCAL
        );
        assert_eq!(
            out[1]
                .updates()
                .any(|v| v.state == Signalled { persistent: false }),
            later != CANCEL
        );
    }
    let mut next = LOCAL.to_vec();
    next[3] |= 0x20;
    let updates = [CANCEL, &next].concat();
    let out = events(&stream(TIMING, &[KEEP, &[], &updates], true));
    assert!(
        out.iter()
            .map(|e| (e.id, e.declaration_id, e.updates().len()))
            .eq([(0, 0, 1), (2, 2, 2), (1, 2, 1)])
    );
    assert_eq!(out[2].updates().next().unwrap().colour_transform_id, 23);
}

#[test]
fn monochrome_accepts_and_ignores_even_conflicting_cti() {
    let gray = include_bytes!("../../../tests/vtm-mono8-p.vvc");
    let aus = stream(gray, &[&[KEEP, CANCEL].concat()], true);
    assert_eq!(aus[0].colour_transforms().len(), 0);
    assert!(events(&aus).is_empty());
}

#[test]
fn a_valid_picture_local_announcement_does_not_become_persistent_via_partial_coverage() {
    let partial = [&[133, 2 + LOCAL.len() as u8, 0x5a, 0xe0][..], LOCAL].concat();
    let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
    units.insert(2, prefix(0, partial));
    units.push(nal(VvcNaluType::EobNut, &[]));
    let out = events(&assemble(units));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].updates().next().unwrap().state, Unknown);
}

#[test]
fn the_first_update_is_not_backfilled_and_a_hidden_cancel_does_not_clear_it() {
    let input = stream(TIMING, &[&[], &[], KEEP], true);
    assert!(
        events(&input)
            .iter()
            .map(|e| (e.id, e.declaration_id))
            .eq([(2, 2), (1, 2)])
    );
    let source = stream(TIMING, &[KEEP, CANCEL, &[]], false);
    let mut dpb = Dpb::default();
    let mut out = Vec::new();
    for (i, au) in source.iter().enumerate() {
        let mut pic = picture(i as i32);
        pic.output = i != 1;
        pic.limits.reorder = 0;
        let mut batch = VvcOutputBatch::new(&pic, 1);
        dpb.store(&pic, i, &mut batch, Default::default(), au.output_signals())
            .unwrap();
        out.extend(batch.colour_transforms);
    }
    assert!(
        out.iter()
            .map(|e| (e.id, e.declaration_id))
            .eq([(0, 0), (2, 0)])
    );
}

#[test]
fn pending_pictures_may_drain_or_be_discarded_but_the_new_sequence_starts_empty() {
    for discard in [false, true] {
        let mut units = reordered();
        units.insert(5, prefix(0, KEEP.to_vec()));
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
        assert!(out.iter().all(|e| e.declaration_id == 0));
    }
}

#[test]
fn partial_cti_preserves_a_source_without_claiming_full_application() {
    let partial = [&[133, 2 + KEEP.len() as u8, 0x5a, 0xe0][..], KEEP].concat();
    for whole in [false, true] {
        let mut body = partial.clone();
        if whole {
            body.extend(KEEP);
        }
        let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
        units.insert(2, prefix(0, body));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let aus = assemble(units);
        let out = events(&aus);
        assert_eq!(out.len(), 2);
        for e in out {
            let update = e.updates().next().unwrap();
            assert_eq!(e.declaration_id, 0);
            assert_eq!(
                update.state,
                if whole {
                    Signalled { persistent: true }
                } else {
                    Unknown
                }
            );
            assert_eq!(
                update.rbsp_offset,
                if whole { partial.len() as u32 + 2 } else { 6 }
            );
        }
    }
}

#[test]
fn promoted_bytes_and_the_other_layers_cancellation_do_not_change_original_sources() {
    use crate::access::{VvcExtractionSource, VvcLayerSurvey, VvcOperatingPoint};
    let mut units = nals(GROUPED);
    units.insert(16, prefix(1, CANCEL.to_vec()));
    units.insert(
        6,
        prefix(0, [&[133, 1 + KEEP.len() as u8, 0x30][..], KEEP].concat()),
    );
    units.insert(6, nal(VvcNaluType::RsvVcl4, &[0x80]));
    let mut splitter = VvcAccessUnitSplitter::default();
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    for (i, n) in units[..15].iter().cloned().enumerate() {
        assert!(splitter.push(n, i).unwrap().is_none());
    }
    let physical = splitter.finish().unwrap().unwrap();
    for layer in [VvcLayerId::BASE, VvcLayerId::try_from(1).unwrap()] {
        let source = physical.colour_transforms(layer).next().unwrap();
        assert_eq!((source.nal, source.rbsp_offset), (7, 5));
    }
    let plan = survey
        .select(
            &physical,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for (n, t) in plan.extract_au(physical.units().to_vec()).unwrap() {
        assert!(reader.push(n, t).unwrap().is_none());
    }
    let au = reader.finish().unwrap().unwrap();
    let batch = VvcOutputOrder::default().observe(&au, 42).unwrap();
    let entry = batch.colour_transforms[0].updates().next().unwrap();
    assert_eq!(entry.rbsp_offset, 2);
    let VvcExtractionSource::Promoted(7, origins) = &au.units()[entry.nal].1 else {
        panic!()
    };
    assert_eq!(origins.original_byte(entry.rbsp_offset), Some(5));

    units.push(nal(VvcNaluType::EobNut, &[]));
    let mut order = VvcLayeredOutputOrder::default();
    let mut all = Vec::new();
    let aus = layered::projected(units);
    for (i, au) in aus.iter().enumerate() {
        for p in au.pictures() {
            assert!(p.colour_transforms().eq(au.colour_transforms(p.layer_id())));
        }
        for b in order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap() {
            all.extend(b.batch.colour_transforms);
        }
    }
    assert!(all.iter().map(|e| (e.id, e.declaration_id)).eq([
        (0, 0),
        (1, 1),
        (2, 0),
        (3, 3),
        (4, 0)
    ]));
    for e in all {
        let update = e.updates().next().unwrap();
        let origin = aus[e.declaration_id / 2]
            .pictures()
            .nth(e.declaration_id % 2)
            .unwrap();
        assert_eq!(origin.colour_transforms().next(), Some(update));
        if e.id == 3 {
            assert_eq!(update.state, Cancelled);
        } else {
            assert_eq!(aus[0].units()[update.nal].0, physical.units()[7].0);
        }
    }
}
