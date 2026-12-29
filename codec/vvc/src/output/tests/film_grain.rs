//! H.274 §§3.47, 8.5.2 and 8.30.3.1. No coefficient tables are
//! needed at output, including when the optional details are omitted.
use super::{drap::prefix, stream_with_updates as stream, *};
use VvcFilmGrainState::{Cancelled, Signalled, Unknown};

// Y frequency filtering, one interval [0, 255] with value 1.
const KEEP: &[u8] = &[19, 6, 1, 32, 0, 0, 255, 88];
const ONCE: &[u8] = &[19, 6, 1, 32, 0, 0, 255, 72];
const CANCEL: &[u8] = &[19, 1, 0xc0];
const RESERVED: &[u8] = &[19, 6, 65, 32, 0, 0, 255, 88];
const ZERO_WIDTH: &[u8] = &[19, 7, 1, 32, 0, 0, 255, 93, 64];
const GROUPED: &[u8] = include_bytes!("../../../tests/vtm-grouped.vvc");
const ACTIVE: VvcFilmGrainState = Signalled { persistent: true };
const LOCAL: VvcFilmGrainState = Signalled { persistent: false };

fn release(aus: &[VvcAccessUnit]) -> Vec<VvcFilmGrainOutput<usize>> {
    let mut order = VvcOutputOrder::default();
    let mut events = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        events.extend(order.observe(au, i).unwrap().film_grain);
    }
    for event in &events {
        let s = event.source;
        assert_eq!(aus[s.id].film_grain_update(), Some((s.nal, s.rbsp_offset)));
    }
    events
}

#[test]
fn a_hidden_cancel_and_a_layer_only_restart_preserve_the_old_pending_generation() {
    let source = stream(VTM, &[KEEP, CANCEL, &[]], false);
    let mut dpb = Dpb::default();
    let mut events = Vec::new();
    for id in 0usize..8 {
        let mut pic = picture((id / 2) as i32);
        pic.layer = VvcLayerId::try_from((id % 2) as u8).unwrap();
        pic.limits.capacity = 8;
        pic.limits.reorder = 7;
        if id == 2 {
            pic.output = false;
        }
        if id >= 6 {
            pic.limits.reorder = 0;
            if id == 6 {
                pic.clvss = true;
                dpb.start_layer(pic.layer).unwrap();
            }
        }
        let input = match id {
            0 | 1 => &source[0],
            2 => &source[1],
            _ => &source[2],
        };
        let mut batch = VvcOutputBatch::new(&pic, 1);
        dpb.store(
            &pic,
            id,
            &mut batch,
            Default::default(),
            input.output_signals(),
        )
        .unwrap();
        if id < 6 {
            assert!(batch.film_grain.is_empty());
        }
        events.extend(batch.film_grain);
    }
    // The new layer 0 CLVS (id 6) starts without a model. Layer 1
    // retains its own update, even at the same POC.
    assert!(events.iter().map(|e| (e.id, e.source.id)).eq([
        (0, 0),
        (1, 1),
        (3, 1),
        (4, 0),
        (5, 1),
        (7, 1),
    ]));
}

#[test]
fn pending_layered_output_can_be_released_discarded_or_rejected_atomically() {
    let mut units = nals(GROUPED);
    units.insert(
        6,
        prefix(0, [&[133, 1 + KEEP.len() as u8, 0x30][..], KEEP].concat()),
    );
    let mut old = VvcLayeredOutputOrder::default();
    for (i, au) in layered::projected(units).iter().enumerate() {
        let batches = old.observe_au(au, &[2 * i, 2 * i + 1]).unwrap();
        assert!(batches.iter().all(|p| p.batch.film_grain.is_empty()));
    }
    let handoff = || VvcOutputOrder::from_pending_output(old.clone().into_pending_output());
    for discard in [false, true] {
        let mut first = nals(&VTM[..306]);
        if discard {
            first[5] = edit(&first[5], |idr| idr[2] |= 0x08);
        }
        let batch = handoff().observe(&assemble(first)[0], 6).unwrap();
        if discard {
            assert_eq!(batch.discarded.len(), 6);
            assert!(batch.film_grain.is_empty());
        } else {
            assert!(batch.film_grain.iter().map(|e| e.id).eq(0..6));
            assert!(batch.film_grain.iter().all(|e| e.source.id == e.id % 2));
        }
    }
    // A bad field closure after the tentative prior bumps rejects
    // the entire transition. A subsequent start cannot replay those events.
    let mut order = handoff();
    let bad = fields::fields(&[fields::TOP_FIRST], true);
    let mut at = None;
    assert!(
        order
            .observe_tracked(&bad[0], 6, |id, signal| at = Some((id, signal)))
            .is_err()
    );
    assert_eq!(at, Some((6, VvcOrderSignal::FieldPair(5))));
    let resumed = order.observe(&assemble(nals(VTM))[0], 7).unwrap();
    assert!(resumed.film_grain.is_empty() && resumed.before.is_empty());
}

#[test]
fn later_decoded_grain_applies_to_already_queued_pictures_and_keeps_its_first_source() {
    // First decoded POC 7 has no SEI. The update is at POC 0 (id 3).
    let mut update = [42, 1, 0x59].repeat(4096);
    update.extend([133, 1 + KEEP.len() as u8, 0x30]);
    update.extend(KEEP);
    update.extend(KEEP);
    let inputs: &[&[u8]] = &[&[], &[], &[], &update];
    let aus = stream(VVENC_B, inputs, true);
    let events = release(&aus);
    assert!(
        events
            .iter()
            .map(|e| e.id)
            .eq([3, 2, 4, 1, 6, 5, 7, 0, 10, 9, 11, 8])
    );
    assert!(events.iter().all(|e| e.source.id == 3 && e.state == ACTIVE));
    assert_eq!(events[0].source.rbsp_offset, 3 * 4096 + 5);
    assert_eq!(aus[0].film_grain_update(), None);
    // Physical EOF supplies no DPB drain.
    assert_eq!(release(&stream(VVENC_B, inputs, false)), events[..7]);
}

#[test]
fn cancel_and_one_picture_replacement_end_history_but_ignored_models_do_not() {
    // Decoding POCs: 7,3,1,0,2,5,4,6,11,9,8,10. POC 4 should not
    // resume the pre-POC 3 model. The POC 6 cancel excludes POC 7.
    let updates: &[&[u8]] = &[
        &[],
        ONCE,
        &[19, 0],
        KEEP,
        RESERVED,
        KEEP,
        &[],
        CANCEL,
        &[],
        &[],
        KEEP,
        ZERO_WIDTH,
    ];
    let aus = stream(VVENC_B, updates, true);
    let events = release(&aus);
    for id in [2, 4, 11] {
        assert_eq!(aus[id].film_grain_update(), None);
    }
    assert!(events.iter().map(|e| (e.id, e.source.id, e.state)).eq([
        (3, 3, ACTIVE),
        (2, 3, ACTIVE),
        (4, 3, ACTIVE),
        (1, 1, LOCAL),
        (5, 5, ACTIVE),
        (7, 7, Cancelled),
        (10, 10, ACTIVE),
        (9, 10, ACTIVE),
        (11, 10, ACTIVE),
        (8, 10, ACTIVE),
    ]));
}

#[test]
fn partial_scope_has_a_source_but_only_a_whole_picture_can_reestablish_the_model() {
    // Subpicture ID 3 is just one of the two selected IDs.
    let partial = [&[133, 2 + KEEP.len() as u8, 0x5a, 0xe0][..], KEEP].concat();
    for (whole, reset) in [(false, false), (false, true), (true, false)] {
        let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
        if reset {
            units.insert(6, prefix(0, CANCEL.to_vec()));
        }
        let mut body = partial.clone();
        if whole {
            body.extend(KEEP);
        }
        units.insert(2, prefix(0, body));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let mut splitter = crate::access::VvcAccessUnitSplitter::default();
        let raw = units
            .iter()
            .enumerate()
            .find_map(|(i, n)| splitter.push(n.clone(), i).unwrap())
            .unwrap();
        let offset = if whole { partial.len() as u32 + 2 } else { 6 };
        assert_eq!(raw.film_grain_update(VvcLayerId::BASE), Some((2, offset)));
        let events = release(&assemble(units));
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0].source,
            VvcSeiSource {
                id: 0,
                nal: 2,
                rbsp_offset: offset
            }
        );
        assert_eq!(events[0].state, if whole { ACTIVE } else { Unknown });
        if reset {
            assert_eq!(events[1].state, Cancelled);
            assert_eq!(events[1].source.id, 1);
        } else {
            assert_eq!(events[1].source, events[0].source);
            assert_eq!(events[1].state, events[0].state);
        }
    }
}

#[test]
fn nested_carrier_indices_address_the_complete_au_and_layers_advance_independently() {
    let mut units = nals(GROUPED);
    units.insert(14, prefix(0, CANCEL.to_vec()));
    units.insert(
        6,
        prefix(0, [&[133, 1 + KEEP.len() as u8, 0x30][..], KEEP].concat()),
    );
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
        assert_eq!(raw.film_grain_update(layer), Some((7, 5)));
        assert_eq!(pu.film_grain_update(), aus[0].film_grain_update(layer));
        let (nal, offset) = pu.film_grain_update().unwrap();
        assert_eq!(offset, 5);
        assert_eq!(aus[0].units()[nal].0, raw.units()[7].0);
        if layer != VvcLayerId::BASE {
            assert!(nal < pu.unit_range().start);
        }
    }
    let mut order = VvcLayeredOutputOrder::default();
    let mut events = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        for pu in order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap() {
            events.extend(pu.batch.film_grain);
        }
    }
    assert!(events.iter().map(|e| (e.id, e.source.id, e.state)).eq([
        (0, 0, ACTIVE),
        (1, 1, ACTIVE),
        (2, 2, Cancelled),
        (3, 1, ACTIVE),
        (5, 1, ACTIVE)
    ]));
    for event in &events {
        let s = event.source;
        let pu = aus[s.id / 2].pictures().nth(s.id % 2).unwrap();
        assert_eq!(pu.film_grain_update(), Some((s.nal, s.rbsp_offset)));
    }
}
