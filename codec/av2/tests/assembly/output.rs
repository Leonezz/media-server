//! Output triggers and producer identities, in decoding order (§§7.21, 7.23).

use super::*;
use access::{open_key_at, show_slot};
use codec_av2::frame::{Av2FrameSources, Av2ReferenceSources};

pub(super) fn displayed_offsets(units: &[Av2TemporalUnit]) -> Vec<usize> {
    let mut order = Av2OutputOrder::default();
    let mut sources = Av2ReferenceSources::default();
    let mut displayed = Vec::new();
    for unit in units {
        let offset = |i: usize| unit.obus()[unit.frames()[i].obu_range().start].offset;
        let releases = order.observe_unit(unit, offset).unwrap();
        assert_eq!(releases.len(), unit.frames().len());
        for (i, (frame, batch)) in unit.frames().iter().zip(releases).enumerate() {
            let producer = offset(i);
            let source = sources.observe(frame, i == 0, producer).unwrap();
            displayed.extend(batch.before);
            match (frame.output(), source) {
                (Av2Output::ShowExisting, Av2FrameSources::ShowExisting(id)) => displayed.push(id),
                (Av2Output::Immediate, Av2FrameSources::References(_)) => displayed.push(producer),
                (Av2Output::NotOutput | Av2Output::Implicit, Av2FrameSources::References(_)) => {}
                _ => panic!("inconsistent AV2 source"),
            }
            displayed.extend(batch.after);
        }
    }
    displayed
}

#[test]
fn avm_hidden_key_and_overlay_have_one_output_and_separate_producers() {
    let units = assemble_records(
        include_bytes!("../data/avm-overlay.ivf"),
        &[
            (44, 343),
            (355, 604),
            (616, 631),
            (643, 689),
            (701, 765),
            (777, 806),
            (818, 860),
            (872, 905),
        ],
    );
    assert_eq!(units.len(), 12);
    let [key, overlay] = units[0].frames() else {
        panic!("two reconstructions")
    };
    assert_eq!(key.output(), Av2Output::NotOutput);
    assert_eq!(overlay.output(), Av2Output::Immediate);
    assert_eq!(key.info().display_order_hint(), Some(0));
    assert_eq!(overlay.info().display_order_hint(), Some(0));
    assert_eq!(overlay.info().reference_slots(), Some(&[0][..]));
    // Frame 11 is pending from TU 1. A cut after TU 3 must not invent a flush.
    assert_eq!(displayed_offsets(&units[..4]), [333]);
    assert_eq!(
        displayed_offsets(&units),
        [333, 575, 510, 618, 645, 451, 736, 779, 703, 820, 874, 357]
    );
}

#[test]
fn hidden_overwrite_and_derived_sef_each_release_their_own_batch() {
    let mut a = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    let key = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    one_output(&mut order, &key, 0).unwrap();
    for (hint, slot) in [(2, 2), (5, 5), (7, 7)] {
        let unit = ordered_picture(
            &mut a,
            Kind::RegularTileGroup,
            Av2Output::Implicit,
            hint,
            slot,
        );
        one_output(&mut order, &unit, hint).unwrap();
    }
    // Replacing slot 2 outputs picture 2. The SEF at hint 6 then outputs
    // picture 5 before the hidden reconstruction and picture 7 after it.
    let hidden = picture_at(Kind::RegularTileGroup, 0, Av2Output::NotOutput, None, 6, 2);
    let unit = assemble(&mut a, vec![td(), hidden, group(Kind::RegularSef, 0xd6)]).unwrap();
    let batch = order.observe_unit(&unit, |i| [6, 8][i]).unwrap();
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[0].before, [2]);
    assert!(batch[0].after.is_empty());
    assert_eq!(batch[1].before, [5]);
    assert_eq!(batch[1].after, [7]);
}

#[test]
fn explicit_sef_does_not_consume_the_selected_pending_output() {
    let mut a = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    let key = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    let pending = assemble(&mut a, vec![td(), regular()]).unwrap();
    let show = assemble(&mut a, vec![td(), show_slot(1, 1)]).unwrap();
    let id = |x: &str| String::from(x);
    let mut sources = Av2ReferenceSources::default();
    for (unit, name) in [(&key, "key"), (&pending, "future")] {
        sources.observe(&unit.frames()[0], true, id(name));
        order.observe_unit(unit, |_| id(name)).unwrap();
    }
    assert_eq!(
        sources.observe(&show.frames()[0], true, id("SEF")),
        Some(Av2FrameSources::ShowExisting(id("future")))
    );
    let batch = order.observe_unit(&show, |_| id("SEF")).unwrap();
    assert!(batch[0].before.is_empty());
    assert_eq!(batch[0].after, ["future"]);
    let key = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    let reset = order.observe_unit(&key, |_| id("key")).unwrap();
    assert!(reset[0].before.is_empty());
}

#[test]
fn first_regular_after_an_olk_flushes_only_earlier_hints() {
    let mut a = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    let key = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    one_output(&mut order, &key, 0).unwrap();
    let open = assemble(&mut a, vec![td(), seq(), open_key_at(4)]).unwrap();
    one_output(&mut order, &open, 4).unwrap();
    let leading = picture_at(Kind::LeadingTileGroup, 0, Av2Output::Implicit, None, 2, 2);
    let lead = assemble(&mut a, vec![td(), leading]).unwrap();
    assert!(one_output(&mut order, &lead, 2).unwrap().before.is_empty());
    let next = ordered_picture(&mut a, Kind::RegularTileGroup, Av2Output::Implicit, 6, 6);
    let release = one_output(&mut order, &next, 6).unwrap();
    assert_eq!(release.before, [2]);
    assert!(release.after.is_empty());
    let restart = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    assert_eq!(one_output(&mut order, &restart, 0).unwrap().before, [4, 6]);
}

#[test]
fn restricted_switch_outputs_pending_pictures_then_restarts_the_hint_epoch() {
    for kind in [Kind::Switch, Kind::RasFrame] {
        let mut a = Av2TemporalAssembler::default();
        let mut order = Av2OutputOrder::default();
        let key = ordered_picture(&mut a, Kind::ClosedLoopKey, Av2Output::Immediate, 12, 0);
        one_output(&mut order, &key, 0).unwrap();
        for hint in [17, 15] {
            let next = ordered_picture(
                &mut a,
                Kind::RegularTileGroup,
                Av2Output::Implicit,
                hint,
                hint % 8,
            );
            one_output(&mut order, &next, hint).unwrap();
        }
        let unit = assemble(&mut a, vec![td(), seq(), open_or_switch(kind, 0)]).unwrap();
        assert_eq!(unit.frames()[0].info().display_order_hint(), Some(1));
        let res = one_output(&mut order, &unit, 1).unwrap();
        assert_eq!(res.before, [15, 17]);
        assert!(res.after.is_empty());
        let next = ordered_picture(&mut a, Kind::RegularTileGroup, Av2Output::Immediate, 2, 2);
        assert!(one_output(&mut order, &next, 2).unwrap().before.is_empty());
    }
}

fn masked_implicit(hint: u8, mask: u8) -> Av2Obu {
    let mut bits = MsbBitWriter::new();
    bits.write_bits(3, 0b111).unwrap(); // first group, MFH 0, sequence 0
    bits.write_bit(false); // intra only
    bits.write_bits(2, 1).unwrap(); // implicit output
    bits.write_bit(false); // default size
    bits.write_bits(7, hint.into()).unwrap();
    bits.write_bits(8, mask.into()).unwrap();
    bits.write_bits(3, 0).unwrap(); // screen content, intra BC, disable CDF
    intra_tools(&mut bits);
    bits.byte_align_zero();
    bits.write_bits(8, 0xb0).unwrap();
    obu(Kind::RegularTileGroup, bits)
}

#[test]
fn multi_slot_refresh_interleaves_writes_and_outputs_each_picture_once() {
    let mut a = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    let sequence = set_inter_flag("enable_short_refresh_frame_flags", false);
    let start = assemble(&mut a, vec![td(), sequence.clone(), clk()]).unwrap();
    one_output(&mut order, &start, 0).unwrap();
    let high = assemble(&mut a, vec![td(), masked_implicit(3, 0b0011_0000)]).unwrap();
    let batch = one_output(&mut order, &high, 13).unwrap();
    assert!(batch.before.is_empty() && batch.after.is_empty());
    // Slot 1 already contains picture 22 when overwriting slot 4 invokes
    // output_frame_buffers(4). Slot 5 is another copy of 13, and writing
    // slot 6 must not make the already displayed picture 22 eligible again.
    let low = assemble(&mut a, vec![td(), masked_implicit(2, 0b0101_0010)]).unwrap();
    let batch = one_output(&mut order, &low, 22).unwrap();
    assert_eq!(batch.before, [22, 13]);
    assert!(batch.after.is_empty());
    let restart = assemble(&mut a, vec![td(), sequence, clk()]).unwrap();
    assert!(
        one_output(&mut order, &restart, 0)
            .unwrap()
            .before
            .is_empty()
    );
}

#[test]
fn overwrite_before_the_first_write_cannot_output_a_later_hint_early() {
    let mut a = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    let sequence = set_inter_flag("enable_short_refresh_frame_flags", false);
    let start = assemble(&mut a, vec![td(), sequence.clone(), clk()]).unwrap();
    one_output(&mut order, &start, 0).unwrap();
    let prior = assemble(&mut a, vec![td(), masked_implicit(4, 0b0010_0100)]).unwrap();
    one_output(&mut order, &prior, 4).unwrap();
    // Slot 2 is overwritten before the current picture can be inserted.
    // Returning the apparent release of picture 4 would establish an
    // impossible display order, since the new hint is only 3.
    let conflict = assemble(&mut a, vec![td(), masked_implicit(3, 0b0000_1100)]).unwrap();
    assert!(one_output(&mut order, &conflict, 3).is_none());
    let next = assemble(&mut a, vec![td(), masked_implicit(5, 0b0001_0000)]).unwrap();
    assert!(one_output(&mut order, &next, 5).is_none());
    let restart = assemble(&mut a, vec![td(), sequence, clk()]).unwrap();
    assert!(
        one_output(&mut order, &restart, 0)
            .unwrap()
            .before
            .is_empty()
    );
}

#[test]
fn repeated_hint_wraps_preserve_the_full_producer_ids() {
    let mut a = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    let start = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    one_output(&mut order, &start, 0).unwrap();
    for odd in (1..512).step_by(2) {
        for (output, hint, slot) in [
            (Av2Output::Implicit, odd + 1, 1),
            (Av2Output::Immediate, odd, 2),
        ] {
            let picture = picture_at(
                Kind::RegularTileGroup,
                0,
                output,
                None,
                (hint % 128) as u8,
                slot,
            );
            let unit = assemble(&mut a, vec![td(), picture]).unwrap();
            assert_eq!(unit.frames()[0].info().display_order_hint(), Some(hint));
            let batch = one_output(&mut order, &unit, hint).unwrap();
            assert!(batch.before.is_empty());
            if output == Av2Output::Implicit {
                assert!(batch.after.is_empty());
            } else {
                assert_eq!(batch.after, [odd + 1]);
            }
        }
    }
}

#[test]
fn identical_payloads_on_different_assembly_branches_do_not_join() {
    let mut a = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    let start = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    one_output(&mut order, &start, 0).unwrap();
    let mut b = a.clone();
    let left = assemble(&mut a, vec![td(), regular()]).unwrap();
    let right = assemble(&mut b, vec![td(), regular()]).unwrap();
    one_output(&mut order, &left, 1).unwrap();
    let next = Av2Obu::decode_exact(&IVF[532..551]).unwrap();
    let other = assemble(&mut b, vec![td(), next]).unwrap();
    assert!(other.follows(&right.position()));
    assert!(!other.follows(&left.position()));
    assert!(one_output(&mut order, &other, 2).is_none());
    let key = assemble(&mut b, vec![td(), seq(), clk()]).unwrap();
    assert!(one_output(&mut order, &key, 3).unwrap().before.is_empty());
}
