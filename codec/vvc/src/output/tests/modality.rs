//! H.274 §8.34.2 and H.266 D.2.2. The full-band interval uses
//! exponent-first syntax. The transient and cancellation bytes are from
//! VTM 24.0 --SEIModalityInfoEnabled with ultraviolet and cancel options.
use super::{drap::prefix, stream_with_updates as stream, *};
use crate::access::VvcAccessUnitSplitter;
use VvcDisplayState::{Cancelled, Signalled, Unknown};
use codec_h26x::{VvcModalityInfo, VvcModalityType};

const KEEP: &[u8] = &[218, 5, 0x45, 0x33, 0x0c, 0x60, 1];
const ONCE: &[u8] = &[218, 6, 7, 0, 0x26, 0x2f, 0x86, 0xc0];
const CANCEL: &[u8] = &[218, 1, 0xc0];
const TIMING: &[u8] = include_bytes!("../../../tests/vtm-shutter-timing.vvc");

fn events(aus: &[VvcAccessUnit]) -> Vec<VvcDisplayOutput<usize, VvcModalityInfo>> {
    let mut order = VvcOutputOrder::default();
    let mut out = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        out.extend(order.observe(au, i).unwrap().modality);
    }
    for event in &out {
        let s = event.source;
        assert_eq!(aus[s.id].modality_update(), Some((s.nal, s.rbsp_offset)));
    }
    out
}

#[test]
fn modality_follows_release_order_and_ignores_future_types() {
    for m in [ONCE, CANCEL] {
        let out = events(&stream(TIMING, &[KEEP, &[], m], true));
        assert!(out.iter().map(|e| (e.id, e.source.id)).eq([(0, 0), (2, 2)]));
        let Signalled(v) = out[0].state else { panic!() };
        assert_eq!(v.mi_modality_type, VvcModalityType::Infrared);
        assert!(v.ignores_vui_colour());
        if m == CANCEL {
            assert_eq!(out[1].state, Cancelled);
        } else {
            let Signalled(v) = out[1].state else { panic!() };
            assert_eq!(v.mi_modality_type, VvcModalityType::Ultraviolet);
            assert!(v.ignores_vui_colour());
        }
    }
    let ignored = stream(TIMING, &[KEEP, &[], &[218, 1, 0x48]], true);
    assert_eq!(ignored[2].modality_update(), None);
    assert!(
        events(&ignored)
            .iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (2, 0), (1, 0)])
    );
    let out = events(&stream(TIMING, &[&[], &[], KEEP], true));
    assert!(out.iter().map(|e| (e.id, e.source.id)).eq([(2, 2), (1, 2)]));
}

#[test]
fn inspecting_pending_pictures_tracks_modality_without_fabricating_an_output() {
    // POC 1 arrives last and can change the colour handling of POC 2.
    for (initial, last, before, after) in [
        (KEEP, CANCEL, true, false),
        (KEEP, ONCE, true, false),
        (&[][..], KEEP, false, true),
        (KEEP, &[][..], true, true),
    ] {
        let aus = stream(TIMING, &[initial, &[], last], false);
        let mut order = VvcOutputOrder::default();
        let mut suppressed = [false; 3];
        for (id, au) in aus.iter().enumerate() {
            let batch = order.observe(au, id).unwrap();
            for update in batch.vui_colour_changes {
                suppressed[update.id] = update.ignore;
            }
            assert!(batch.modality.iter().all(|m| m.id != 1));
            if id == 1 {
                assert_eq!(suppressed, [before, before, false]);
            }
        }
        assert_eq!(suppressed, [before, after, last != CANCEL]);
    }
}

#[test]
fn nested_modality_preserves_physical_and_selected_layer_ownership() {
    let mut units = nals(include_bytes!("../../../tests/vtm-ilrp.vvc"));
    units.insert(6, prefix(0, [&[133, 8, 0x30][..], KEEP].concat()));
    units.push(nal(VvcNaluType::EobNut, &[]));
    let mut splitter = VvcAccessUnitSplitter::default();
    let first = units
        .iter()
        .enumerate()
        .find_map(|(i, n)| splitter.push(n.clone(), i).unwrap())
        .unwrap();
    let aus = layered::projected(units);
    let mut order = VvcLayeredOutputOrder::default();
    let mut out = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        for pu in au.pictures() {
            let layer = pu.layer_id();
            assert_eq!(pu.modality_update(), au.modality_update(layer));
            if i == 0 {
                assert_eq!(first.modality_update(layer), Some((6, 5)));
            }
        }
        for pu in order.observe_au(au, &[i * 2, i * 2 + 1]).unwrap() {
            out.extend(pu.batch.modality);
        }
    }
    assert!(
        out.iter()
            .map(|e| (e.id, e.source.id))
            .eq([(1, 1), (3, 1), (5, 1)])
    );
    let s = out[0].source;
    assert_eq!(
        aus[0].pictures().nth(1).unwrap().modality_update(),
        Some((s.nal, s.rbsp_offset))
    );
}

#[test]
fn modality_partial_subpictures_and_omitted_sources_are_scoped() {
    for persistent in [false, true] {
        let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
        let mut raw = [42, 1, 0x59].repeat(4096);
        raw.extend([133, 5, 0x5a, 0xe0]);
        raw.extend(CANCEL);
        if persistent {
            raw.extend([133, 9, 0x5a, 0x60]);
            raw.extend(KEEP);
        }
        units.insert(2, prefix(0, raw));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let out = events(&assemble(units));
        assert_eq!(out.len(), if persistent { 2 } else { 1 });
        assert!(out.iter().all(|e| e.state == Unknown
            && e.source.rbsp_offset == 4096 * 3 + if persistent { 13 } else { 6 }));
    }
}

#[test]
fn modality_conflicting_nested_content_is_rejected_before_projection() {
    for (other, valid) in [(KEEP, true), (ONCE, false), (CANCEL, false)] {
        let payload = [KEEP, &[133, 1 + other.len() as u8, 0x30], other].concat();
        let mut units = nals(&VTM[..306]);
        units.insert(5, prefix(0, payload));
        assert_eq!(VvcAccessUnit::try_new(None, units.clone()).is_ok(), valid);
        let mut splitter = VvcAccessUnitSplitter::default();
        let result = units
            .into_iter()
            .enumerate()
            .try_for_each(|(i, n)| splitter.push(n, i).map(drop))
            .and_then(|()| splitter.finish().map(drop));
        assert_eq!(result.is_ok(), valid);
    }
}

#[test]
fn hidden_pictures_and_closed_clvs_do_not_leak_modality() {
    let aus = stream(TIMING, &[KEEP, CANCEL], false);
    let mut dpb = Dpb::default();
    let mut released = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        let mut pic = picture(i as i32);
        pic.output = i != 1;
        pic.limits.reorder = 0;
        let mut batch = VvcOutputBatch::new(&pic, 1);
        dpb.store(&pic, i, &mut batch, Default::default(), au.output_signals())
            .unwrap();
        released.extend(batch.modality);
    }
    assert!(
        released
            .iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (2, 0)])
    );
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
        assert!(out.iter().all(|e| e.source.id == 0));
    }
}
