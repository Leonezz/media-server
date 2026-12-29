//! H.274 §8.35.2. The tag, cancellation and comment syntax here follows
//! VTM 24.0 TDI payloads. The stream releases pictures in order 0, 2, 1.
use super::{drap::prefix, stream_with_updates as stream, *};
use crate::output::text::Budget;
use VvcTextDescriptionState::{Signalled, Unknown};
use codec_h26x::VvcTextPurpose::{self, Comment, Copyright};
const TIMING: &[u8] = include_bytes!("../../../tests/vtm-shutter-timing.vvc");
const KEEP: &[u8] = b"\xdb\x0c\x03\x01\x6d\0en\0Blue\0";
const ONCE: &[u8] = b"\xdb\x0c\x03\x01\x6c\0en\0Once\0";
const CANCEL: &[u8] = &[219, 3, 3, 1, 0x6f];
const ALL: &[u8] = &[219, 2, 3, 0xc0];

fn named(purpose: VvcTextPurpose, id: u16) -> Vec<u8> {
    let mut item = KEEP.to_vec();
    item[2] = purpose.into();
    item[3..5].copy_from_slice(&((id << 2) | 1).to_be_bytes());
    item
}

fn events(aus: &[VvcAccessUnit]) -> Vec<VvcTextDescriptionsOutput<usize>> {
    let mut order = VvcOutputOrder::default();
    let mut out = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        out.extend(order.observe(au, i).unwrap().text_descriptions);
    }
    for event in &out {
        assert_eq!(event.len(), event.entries().count());
        assert!(event.updates().eq(aus[event.id].text_description_updates()));
        for entry in event.entries() {
            assert_eq!(event.get(entry.purpose, entry.id), Some(entry));
            let source = entry.source;
            assert!(
                aus[source.id]
                    .text_description_updates()
                    .any(
                        |u| (u.nal, u.rbsp_offset) == (source.nal, source.rbsp_offset)
                            && u.signal.purpose == entry.purpose
                            && u.signal.id.is_none_or(|id| id == entry.id)
                    )
            );
        }
    }
    out
}

#[test]
fn text_descriptions_replace_previous_keys_in_release_order() {
    let first = [KEEP, &named(Comment, 92), &named(Copyright, 91)].concat();
    for update in [ALL, CANCEL, ONCE] {
        let out = events(&stream(TIMING, &[&first, &[], update], true));
        assert!(out.iter().map(|e| e.id).eq([0, 2, 1]));
        assert_eq!(out[0].len(), 3);
        assert_eq!(out[1].updates().len(), 1);
        assert_eq!(out[2].updates().len(), 0);
        if update == ONCE {
            let now = out[1].get(Comment, 91).unwrap();
            assert_eq!(now.source.id, 2);
            assert!(matches!(
                now.state,
                Signalled {
                    persistent: false,
                    ..
                }
            ));
        } else {
            assert_eq!(out[1].get(Comment, 91), None);
        }
        assert_eq!(out[2].get(Comment, 91), None);
        assert_eq!(out[2].get(Comment, 92).is_some(), update != ALL);
        assert_eq!(out[2].get(Copyright, 91).unwrap().source.id, 0);
    }
    for update in [
        [ALL, KEEP].concat(),
        [KEEP, ALL].concat(),
        [KEEP, CANCEL].concat(),
    ] {
        let out = events(&stream(TIMING, &[&first, &[], &update], true));
        assert_eq!(out[2].get(Comment, 91).unwrap().source.id, 2);
        assert_eq!(out[2].get(Comment, 92).is_some(), update.ends_with(CANCEL));
    }
    let out = events(&stream(TIMING, &[KEEP, &[], CANCEL], true));
    assert_eq!(out.len(), 2);
    assert!(out[1].is_empty());
    assert_eq!(out[1].updates().len(), 1);
}

#[test]
fn text_descriptions_disambiguate_exact_repetitions_and_transient_conflicts() {
    let other = b"\xdb\x0c\x03\x01\x6d\0en\0Gold\0";
    for (update, expected) in [(KEEP, true), (other, false), (ONCE, false)] {
        let combined = [KEEP, &[133, 1 + update.len() as u8, 0x30], update].concat();
        let out = events(&stream(TIMING, &[&combined], true));
        assert_eq!(out[0].updates().len(), 2);
        assert_eq!(out[0].get(Comment, 91).unwrap().state != Unknown, expected);
        assert_eq!(
            out[1].get(Comment, 91).unwrap().state != Unknown,
            update != other
        );
        assert_eq!(out[2].additional_bytes(Some(&out[1])), 0);
    }
}

#[test]
fn text_descriptions_share_unchanged_id_pages() {
    let first: Vec<_> = (1..=256).flat_map(|id| named(Comment, id)).collect();
    let out = events(&stream(TIMING, &[&first, &[], KEEP], true));
    assert!(out.iter().all(|event| event.len() == 256));
    let changed = out[1].additional_bytes(Some(&out[0]));
    assert!(changed > 0 && changed < out[1].additional_bytes(None) / 2);
    assert_eq!(out[2].additional_bytes(Some(&out[1])), 0);
    assert_eq!(out[2].get(Comment, 91).unwrap().source.id, 2);
    assert_eq!(out[0].get(Comment, 91).unwrap().source.id, 0);
    assert_eq!(out[2].get(Comment, 92).unwrap().source.id, 0);
    assert_eq!(out[0].clone().additional_bytes(Some(&out[0])), 0);
}

#[test]
fn text_descriptions_track_partial_omitted_and_whole_declarations() {
    let partial = [&[133, 2 + KEEP.len() as u8, 0x5a, 0xe0][..], KEEP].concat();
    for whole in [false, true] {
        let mut raw = [42, 1, 0x59].repeat(4096);
        raw.extend(&partial);
        if whole {
            raw.extend(KEEP);
        }
        let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
        units.insert(2, prefix(0, raw));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let out = events(&assemble(units));
        assert_eq!(out.len(), 2);
        let offset = 4096 * 3 + if whole { partial.len() as u32 + 2 } else { 6 };
        for event in out {
            let v = event.get(Comment, 91).unwrap();
            assert_eq!(
                v.source,
                VvcSeiSource {
                    id: 0,
                    nal: 2,
                    rbsp_offset: offset
                }
            );
            assert_eq!(
                v.state,
                if whole {
                    Signalled {
                        persistent: true,
                        count: 1,
                        omitted: true,
                    }
                } else {
                    Unknown
                }
            );
        }
    }
}

#[test]
fn text_descriptions_partial_cancellations_keep_uncertainty_until_a_whole_update() {
    let first = [KEEP, &named(Comment, 92), &named(Comment, 256)].concat();
    for update in [ALL, CANCEL, ONCE] {
        let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
        let partial = [&[133, 2 + update.len() as u8, 0x5a, 0xe0][..], update].concat();
        units.insert(2, prefix(0, partial));
        let partial = assemble(units);
        let input = stream(TIMING, &[&first, &[], KEEP], true);
        let mut history = None;
        let mut out = Vec::new();
        let mut budget = Budget::default();
        // Exercise release directly with already-resolved picture scopes.
        for (id, au) in [&input[0], &partial[0], &input[1], &input[2]]
            .into_iter()
            .enumerate()
        {
            let group = au.output_signals().text;
            budget.queue(group).unwrap();
            budget
                .release(id, group.cloned(), &mut history, &mut out)
                .unwrap();
        }
        assert_eq!(out[0].len(), 3);
        for event in &out[1..3] {
            let item = event.get(Comment, 91).unwrap();
            assert_eq!(
                (item.state, item.source.id, item.source.rbsp_offset),
                (Unknown, 1, 6)
            );
        }
        let restored = out[3].get(Comment, 91).unwrap();
        assert!(matches!(restored.state, Signalled { .. }));
        assert_eq!(restored.source.id, 3);
        for id in [92, 256] {
            let v = out[3].get(Comment, id).unwrap();
            assert_eq!(v.state == Unknown, update == ALL);
            assert_eq!(v.source.id, usize::from(update == ALL));
        }
    }
}

#[test]
fn text_descriptions_preserve_the_source_picture_and_selected_au_index() {
    let mut units = nals(include_bytes!("../../../tests/vtm-ilrp.vvc"));
    units.insert(
        6,
        prefix(0, [&[133, 1 + KEEP.len() as u8, 0x30][..], KEEP].concat()),
    );
    units.push(nal(VvcNaluType::EobNut, &[]));
    let aus = layered::projected(units);
    let mut order = VvcLayeredOutputOrder::default();
    let mut out = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        for pu in order.observe_au(au, &[i * 2, i * 2 + 1]).unwrap() {
            out.extend(pu.batch.text_descriptions);
        }
    }
    assert!(out.iter().map(|e| e.id).eq([1, 3, 5]));
    let first = aus[0].pictures().nth(1).unwrap();
    let update = first.text_description_updates().next().unwrap();
    assert_eq!(out[0].updates().next(), Some(update));
    assert!(out.iter().all(|e| e.get(Comment, 91).unwrap().source
        == VvcSeiSource {
            id: 1,
            nal: update.nal,
            rbsp_offset: update.rbsp_offset
        }));
}

#[test]
fn text_descriptions_do_not_leak_across_discards_hidden_pictures_or_new_clvs() {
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
        released.extend(batch.text_descriptions);
    }
    assert!(
        released
            .iter()
            .map(|e| (e.id, e.get(Comment, 91).unwrap().source.id))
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
        assert!(
            out.iter()
                .all(|e| e.get(Comment, 91).unwrap().source.id == 0)
        );
    }
}

#[test]
fn text_descriptions_bound_queued_updates_and_all_live_history_keys_separately() {
    const N: usize = 4096;
    const SLOTS: usize = codec_h26x::VvcSeiMessages::MAX_LAYER_TARGETS / N;
    let many: Vec<_> = (1..=N as u16).flat_map(|id| named(Comment, id)).collect();
    let aus = stream(TIMING, &[&many, KEEP, &named(Comment, N as u16 + 1)], true);
    let groups: Vec<_> = aus
        .iter()
        .map(|au| au.output_signals().text.unwrap())
        .collect();
    let mut budget = Budget::default();
    let mut history = vec![None; SLOTS];
    for _ in 0..SLOTS {
        budget.queue(Some(groups[0])).unwrap();
    }
    assert!(budget.queue(Some(groups[1])).is_err());
    for slot in &mut history {
        budget
            .release(0, Some(groups[0].clone()), slot, &mut Vec::new())
            .unwrap();
    }
    let mut out = Vec::new();
    let mut release = |budget: &mut Budget, i: usize, out: &mut Vec<_>| {
        budget.queue(Some(groups[i])).unwrap();
        budget.release(i, Some(groups[i].clone()), &mut history[0], out)
    };
    release(&mut budget, 1, &mut out).unwrap();
    assert!(release(&mut budget.clone(), 2, &mut out).is_err());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].len(), N);
    budget.retire(history.pop().unwrap());
    budget.queue(Some(groups[2])).unwrap();
    budget
        .release(2, Some(groups[2].clone()), &mut history[0], &mut out)
        .unwrap();
    assert_eq!(out[1].len(), N + 1);
}
