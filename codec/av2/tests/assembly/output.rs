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
    assert_eq!(order.clone().finish(), [13]);
    // Slot 1 already contains picture 22 when overwriting slot 4 invokes
    // output_frame_buffers(4). Slot 5 is another copy of 13, and writing
    // slot 6 must not make the already displayed picture 22 eligible again.
    let low = assemble(&mut a, vec![td(), masked_implicit(2, 0b0101_0010)]).unwrap();
    let batch = one_output(&mut order, &low, 22).unwrap();
    assert_eq!(batch.before, [22, 13]);
    assert!(batch.after.is_empty());
    assert!(order.clone().finish().is_empty());
    let restart = assemble(&mut a, vec![td(), sequence, clk()]).unwrap();
    assert!(
        one_output(&mut order, &restart, 0)
            .unwrap()
            .before
            .is_empty()
    );
}

// The original SVT tile bytes are intact. The longer sequence advertises
// max_tlayer_id = 1 with default dependencies. The second IVF record contains
// an implicit reconstruction at hint 2, then an immediate display at hint 1.
// AVM v1.0.0 displays the original three pictures for all three valid pairs.
fn temporal_svt(future: u8, current: u8) -> Av2CodecResult<Vec<Av2TemporalUnit>> {
    let mut ivf = IVF.to_vec();
    ivf.splice(
        46..68,
        [
            0x16, 0x04, 0x80, 0x0a, 0x04, 0x19, 0xbf, 0xdf, 0x54, 0x20, 0xf1, 0x77, 0x34, 0x98,
            0xc5, 0x95, 0x8b, 0xf7, 0xa6, 0xe6, 0x8a, 0xd0, 0x80,
        ],
    );
    ivf[32..36].copy_from_slice(&243u32.to_le_bytes());
    for (index, t) in [(303, future), (534, current)] {
        assert_eq!(ivf[index], 0x1c);
        ivf[index] |= t;
    }
    let bytes = Bytes::from(ivf);
    let mut a = Av2TemporalAssembler::default();
    let mut units = Vec::new();
    for range in [44..287, 299..552] {
        let mut offset = range.start;
        for obu in Av2ObuStream::decode_exact(bytes.slice(range.clone()))?.obus {
            let len = obu.encoded_len();
            if let Some(unit) = a.push(offset, obu)? {
                units.push(unit);
            }
            offset += len;
        }
        assert_eq!(offset, range.end);
    }
    units.push(a.finish()?.unwrap());
    Ok(units)
}

#[test]
fn temporal_layers_share_one_output_order_for_the_svt_stream() {
    for (future, current) in [(0, 0), (0, 1), (1, 1)] {
        let units = temporal_svt(future, current).unwrap();
        assert_eq!(units.len(), 3);
        assert_eq!(units[0].config().unwrap().syntax().prefix.max_tlayer_id, 1);
        assert_eq!(units[1].frames()[0].header().tlayer_id(), future);
        assert_eq!(units[2].frames()[0].header().tlayer_id(), current);
        assert_eq!(displayed_offsets(&units), [69, 533, 301]);
    }
    // T0 cannot reference the future T1 picture with the default dependency map.
    assert!(temporal_svt(1, 0).is_err());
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
    let conflict = assemble(&mut a, vec![td(), masked_implicit(3, 0b0000_1100)]).unwrap_err();
    assert!(matches!(
        conflict,
        Av2CodecError::Assembly {
            offset: 2,
            problem: Problem::OutputOrder { mlayer: 0, hint: 3 }
        }
    ));
    assert!(matches!(
        assemble(&mut a, vec![td(), masked_implicit(5, 0b0001_0000)]),
        Err(Av2CodecError::Assembly {
            problem: Problem::MissingSequence(0),
            ..
        })
    ));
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

// Two independent streams, XLayers 0 and 1. The second allocation raises
// the aggregate level and begins a new CMVS at a CLK (§7.3.2).
pub(super) fn operation(changed: bool) -> Av2Obu {
    let mut raw = [0x08, 0x50, 0x04, 0x24, 0x40, 0x00, 0x02, 0x42, 0x70];
    if changed {
        raw[3] ^= 8;
    }
    Av2Obu::decode_exact(&raw[..]).unwrap()
}

fn multistream_with_pending(a: &mut Av2TemporalAssembler, order: &mut Av2OutputOrder<usize>) {
    let start = assemble(
        a,
        vec![
            td(),
            operation(false),
            seq(),
            clk(),
            in_extended_layer(seq(), 1),
            in_extended_layer(clk(), 1),
        ],
    )
    .unwrap();
    assert!(!start.ends_previous_multistream());
    assert!(start.is_closed_random_access());
    let releases = order.observe_unit(&start, |i| i).unwrap();
    assert!(
        releases
            .iter()
            .all(|r| r.before.is_empty() && r.after.is_empty())
    );
    for (slot, hint) in [(4, 4), (2, 2)] {
        let future = picture_at(
            Kind::RegularTileGroup,
            0,
            Av2Output::Implicit,
            None,
            hint,
            slot,
        );
        let next = assemble(a, vec![td(), future.clone(), in_extended_layer(future, 1)]).unwrap();
        let batch = order
            .observe_unit(&next, |i| i * 10 + usize::from(hint))
            .unwrap();
        assert_eq!(batch.len(), 2);
        assert!(
            batch
                .iter()
                .all(|r| r.before.is_empty() && r.after.is_empty())
        );
    }
}

#[test]
fn a_change_within_the_same_cmvs_needs_compatible_output_order() {
    let mut order = Av2OutputOrder::default();
    multistream_with_pending(&mut Av2TemporalAssembler::default(), &mut order);
    for monotonic in [false, true] {
        let sequence = if monotonic {
            enable_inter_flag("monotonic_output_order_flag")
        } else {
            seq()
        };
        let restart = assemble(
            &mut Av2TemporalAssembler::default(),
            vec![td(), operation(false), sequence, clk()],
        )
        .unwrap();
        assert_eq!(order.accepts_reconfiguration(&restart), !monotonic);
    }
    assert_eq!(order.finish(), [2, 4, 12, 14]);
}

#[test]
fn a_replacement_ending_the_cmvs_releases_all_old_streams_in_order() {
    let mut a = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    multistream_with_pending(&mut a, &mut order);
    // The new entry has a fresh assembler, with no shared position or DPB.
    for records in [
        vec![td(), seq(), clk()],
        vec![td(), operation(true), seq(), clk()],
    ] {
        let mut next = Av2TemporalAssembler::default();
        let restart = assemble(&mut next, records).unwrap();
        assert!(restart.is_closed_random_access());
        assert!(order.accepts_reconfiguration(&restart));
        let batch = order
            .clone()
            .observe_reconfigured_unit(&restart, |i| i + 20)
            .unwrap();
        assert_eq!(batch[0].before, [2, 4, 12, 14]);
        let dependent = assemble(
            &mut next,
            vec![
                td(),
                picture_at(Kind::RegularTileGroup, 0, Av2Output::Implicit, None, 1, 1),
            ],
        )
        .unwrap();
        assert!(
            order
                .clone()
                .observe_reconfigured_unit(&dependent, |_| 30)
                .is_none()
        );
    }
}

#[test]
fn a_continuous_msdo_releases_each_stream_at_its_own_key_across_sample_entries() {
    let mut a = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    multistream_with_pending(&mut a, &mut order);
    assert_eq!(order.clone().finish(), [2, 4, 12, 14]);
    let mut interrupted = order.clone();
    interrupted.reset();
    assert!(interrupted.finish().is_empty());
    let mut next = Av2TemporalAssembler::default();
    let both = assemble(
        &mut next,
        vec![
            td(),
            operation(false),
            seq(),
            clk(),
            in_extended_layer(seq(), 1),
            in_extended_layer(clk(), 1),
        ],
    )
    .unwrap();
    let batch = order
        .clone()
        .observe_reconfigured_unit(&both, |i| i + 20)
        .unwrap();
    assert_eq!(batch[0].before, [2, 4]);
    assert_eq!(batch[1].before, [12, 14]);

    // The same logical streams move from X0/X1 to X1/X2. X1 now
    // releases stream 0, even though X1 used to belong to stream 1.
    let data = include_bytes!("../data/avm-x-closed.obu");
    let renamed = assemble_records(data, &[(112, 203)]);
    let batch = order
        .clone()
        .observe_reconfigured_unit(&renamed[0], |i| i + 20)
        .unwrap();
    assert_eq!(renamed[0].frames()[0].header().xlayer_id(), 1);
    assert_eq!(batch[0].before, [2, 4]);
    assert_eq!(batch[1].before, [12, 14]);

    let mut next = Av2TemporalAssembler::default();
    let first = assemble(&mut next, vec![td(), operation(false), seq(), clk()]).unwrap();
    let batch = order.observe_reconfigured_unit(&first, |_| 20).unwrap();
    assert_eq!(batch[0].before, [2, 4]);
    assert_eq!(order.clone().finish(), [12, 14]);
    let second_key = || {
        vec![
            td(),
            operation(false),
            in_extended_layer(seq(), 1),
            in_extended_layer(clk(), 1),
        ]
    };
    let second = assemble(&mut next, second_key()).unwrap();
    assert_eq!(
        order.clone().observe_unit(&second, |_| 21).unwrap()[0].before,
        [12, 14]
    );
    let replaced = assemble(&mut Av2TemporalAssembler::default(), second_key()).unwrap();
    assert_eq!(
        order
            .clone()
            .observe_reconfigured_unit(&replaced, |_| 21)
            .unwrap()[0]
            .before,
        [12, 14]
    );
    // A gap cancels pending displays even if the same MSDO is repeated.
    order.reset();
    assert!(
        order.observe_unit(&second, |_| 21).unwrap()[0]
            .before
            .is_empty()
    );
}

#[test]
fn cmvs_end_flushes_every_stream_before_the_new_first_instruction() {
    for changed in [true, false] {
        let mut a = Av2TemporalAssembler::default();
        let mut order = Av2OutputOrder::default();
        multistream_with_pending(&mut a, &mut order);
        let mut records = vec![td()];
        if changed {
            records.push(operation(true));
        }
        // With no MSDO or activated global LCR, the CLK ends the old
        // multistream and starts a plain single-stream sequence.
        records.extend([seq(), clk()]);
        let new = assemble(&mut a, records).unwrap();
        assert!(new.ends_previous_multistream());
        let batch = one_output(&mut order, &new, 20).unwrap();
        assert_eq!(batch.before, [2, 4, 12, 14]);
        assert!(batch.after.is_empty());
        let next = assemble(&mut a, vec![td(), regular()]).unwrap();
        let batch = one_output(&mut order, &next, 21).unwrap();
        assert!(batch.before.is_empty() && batch.after.is_empty());
        let mut records = vec![td(), operation(true), seq(), clk()];
        records.extend([in_extended_layer(seq(), 1), in_extended_layer(clk(), 1)]);
        let restarted = assemble(&mut a, records).unwrap();
        let outputs = order.observe_unit(&restarted, |i| 30 + i).unwrap();
        assert_eq!(outputs[0].before, [21]);
        assert!(outputs[1].before.is_empty());
    }
}

#[test]
fn local_clk_and_absent_stream_do_not_flush_other_streams() {
    let mut a = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    multistream_with_pending(&mut a, &mut order);
    let restart = assemble(&mut a, vec![td(), operation(false), seq(), clk()]).unwrap();
    assert!(!restart.ends_previous_multistream());
    assert!(!restart.is_closed_random_access());
    assert_eq!(one_output(&mut order, &restart, 22).unwrap().before, [2, 4]);
    // X1 skipped that TU. Its own order and references must have survived.
    let trigger = picture_at(Kind::RegularTileGroup, 0, Av2Output::Immediate, None, 1, 1);
    let next = assemble(&mut a, vec![td(), in_extended_layer(trigger, 1)]).unwrap();
    let batch = one_output(&mut order, &next, 23).unwrap();
    assert!(batch.before.is_empty());
    assert_eq!(batch.after, [12]);
    let end = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    assert_eq!(one_output(&mut order, &end, 24).unwrap().before, [14]);
}

#[test]
fn a_cmvs_boundary_cannot_bridge_a_gap_or_publish_a_second_flush() {
    let mut a = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    multistream_with_pending(&mut a, &mut order);
    let trigger = picture_at(Kind::RegularTileGroup, 0, Av2Output::Immediate, None, 1, 1);
    let _skipped = assemble(&mut a, vec![td(), trigger]).unwrap();
    let end = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    assert!(end.ends_previous_multistream());
    assert!(one_output(&mut order, &end, 0).unwrap().before.is_empty());
    assert!(one_output(&mut order, &end, 1).unwrap().before.is_empty());
}

#[test]
fn all_old_releases_are_attributed_to_the_first_instruction_only() {
    let mut a = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    multistream_with_pending(&mut a, &mut order);
    let changed = assemble(
        &mut a,
        vec![
            td(),
            operation(true),
            seq(),
            clk(),
            in_extended_layer(seq(), 1),
            in_extended_layer(clk(), 1),
        ],
    )
    .unwrap();
    assert!(changed.ends_previous_multistream());
    let batch = order.observe_unit(&changed, |i| 20 + i).unwrap();
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[0].before, [2, 4, 12, 14]);
    assert!(batch[0].after.is_empty());
    assert!(batch[1].before.is_empty() && batch[1].after.is_empty());
}

#[test]
fn a_new_embedded_layer_sequence_does_not_hide_the_proven_cmvs_flush() {
    let mut a = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    multistream_with_pending(&mut a, &mut order);
    let new = assemble(&mut a, vec![td(), embedded_sequence(true), embedded_key(0)]).unwrap();
    assert!(new.ends_previous_multistream());
    let batch = one_output(&mut order, &new, 50).unwrap();
    assert_eq!(batch.before, [2, 4, 12, 14]);
    assert!(batch.after.is_empty());
    // Replaying an independent CLK does not release the old CMVS again.
    assert!(one_output(&mut order, &new, 51).unwrap().before.is_empty());
    let fresh = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    assert!(
        one_output(&mut order, &fresh, 52)
            .unwrap()
            .before
            .is_empty()
    );
}

// Three embedded layers. M2 depends on M1. M1 optionally depends on M0.
pub(super) fn embedded_sequence(transitive: bool) -> Av2Obu {
    Av2Obu::decode_exact(
        &[
            0x16,
            4,
            0x88,
            0x0a,
            1,
            0x46,
            0x6f,
            0xf7,
            0xd5,
            if transitive { 0x7c } else { 0x6c },
            0x41,
            0xe2,
            0xee,
            0x69,
            0x31,
            0x8b,
            0x2b,
            0x17,
            0xef,
            0x4d,
            0xcd,
            0x15,
            0xa1,
        ][..],
    )
    .unwrap()
}

pub(super) fn in_embedded_layer(obu: Av2Obu, m: u8) -> Av2Obu {
    let header = Av2ObuHeader::try_new(obu.header().obu_type, 0, Some((m, 0))).unwrap();
    Av2Obu::try_new(header, obu.payload().clone()).unwrap()
}

fn embedded_key(m: u8) -> Av2Obu {
    // Key at hint 4. A multi-layer CLK explicitly selects its refresh slot.
    let slot = [3, 0x43, 0x83][usize::from(m)];
    let raw = [8, 0x10, 0xe2, 8, slot, 0xe0, 0, 0, 0xb0];
    in_embedded_layer(Av2Obu::decode_exact(&raw[..]).unwrap(), m)
}

fn embedded_picture(m: u8, output: Av2Output, hint: u8, slot: u8) -> Av2Obu {
    in_embedded_layer(
        picture_at(Kind::RegularTileGroup, 0, output, None, hint, slot),
        m,
    )
}

fn embedded_start(
    a: &mut Av2TemporalAssembler,
    order: &mut Av2OutputOrder<usize>,
    transitive: bool,
) {
    let key = assemble(
        a,
        vec![
            td(),
            embedded_sequence(transitive),
            embedded_key(0),
            embedded_key(1),
            embedded_key(2),
        ],
    )
    .unwrap();
    let batch = order.observe_unit(&key, |i| 40 + i).unwrap();
    assert_eq!(batch.len(), 3);
    assert!(
        batch
            .iter()
            .all(|b| b.before.is_empty() && b.after.is_empty())
    );
}

#[test]
fn embedded_positions_distinguish_equal_hints_and_stop_at_missing_layers() {
    let mut a = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    embedded_start(&mut a, &mut order, true);
    let future = assemble(
        &mut a,
        vec![
            td(),
            embedded_picture(0, Av2Output::Implicit, 6, 3),
            embedded_picture(1, Av2Output::Implicit, 6, 4),
            embedded_picture(2, Av2Output::Implicit, 6, 5),
        ],
    )
    .unwrap();
    let outputs = order.observe_unit(&future, |i| 60 + i).unwrap();
    assert!(
        outputs
            .iter()
            .all(|b| b.before.is_empty() && b.after.is_empty())
    );
    // (5, 0) cannot skip the absent (5, 1), even when all of hint 6 is ready.
    let lower = assemble(
        &mut a,
        vec![td(), embedded_picture(0, Av2Output::Immediate, 5, 0)],
    )
    .unwrap();
    let batch = one_output(&mut order, &lower, 50).unwrap();
    assert!(batch.before.is_empty() && batch.after.is_empty());
    let upper = assemble(
        &mut a,
        vec![td(), embedded_picture(2, Av2Output::Immediate, 5, 2)],
    )
    .unwrap();
    let batch = one_output(&mut order, &upper, 52).unwrap();
    assert!(batch.before.is_empty());
    assert_eq!(batch.after, [60, 61, 62]);
    // A lower embedded position with the same hint comes before the trigger.
    let pair = assemble(
        &mut a,
        vec![
            td(),
            embedded_picture(0, Av2Output::Implicit, 7, 0),
            embedded_picture(1, Av2Output::Immediate, 7, 1),
        ],
    )
    .unwrap();
    let batch = order.observe_unit(&pair, |i| 70 + i).unwrap();
    assert!(batch[0].before.is_empty() && batch[0].after.is_empty());
    assert_eq!(batch[1].before, [70]);
    assert!(batch[1].after.is_empty());
}

#[test]
fn a_derived_sef_uses_the_selected_slots_embedded_layer() {
    for derive in [true, false] {
        let mut a = Av2TemporalAssembler::default();
        let mut order = Av2OutputOrder::default();
        embedded_start(&mut a, &mut order, true);
        let hidden = embedded_picture(0, Av2Output::NotOutput, 6, 3);
        let shown = embedded_picture(0, Av2Output::Immediate, 5, 4);
        let unit = assemble(&mut a, vec![td(), hidden, shown]).unwrap();
        order.observe_unit(&unit, |i| 50 + i).unwrap();
        let pending = assemble(
            &mut a,
            vec![td(), embedded_picture(2, Av2Output::Implicit, 6, 5)],
        )
        .unwrap();
        one_output(&mut order, &pending, 62).unwrap();
        let show = if derive {
            group(Kind::RegularSef, 0xde)
        } else {
            show_slot(3, 6)
        };
        let sef = assemble(&mut a, vec![td(), in_embedded_layer(show, 1)]).unwrap();
        assert_eq!(sef.frames()[0].info().display_order_hint(), Some(6));
        let batch = one_output(&mut order, &sef, 61).unwrap();
        assert!(batch.before.is_empty());
        // Derived target (6,0) stops at absent (6,1). Explicit (6,1)
        // releases (6,2) immediately, with the same selected slot.
        assert_eq!(batch.after, if derive { vec![] } else { vec![62] });
        let end = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
        assert_eq!(
            one_output(&mut order, &end, 80).unwrap().before,
            if derive { vec![62] } else { vec![] }
        );
    }
}

#[test]
fn a_restricted_switch_only_targets_slots_from_dependent_layers() {
    for transitive in [true, false] {
        let mut a = Av2TemporalAssembler::default();
        let mut order = Av2OutputOrder::default();
        embedded_start(&mut a, &mut order, transitive);
        let pending = assemble(
            &mut a,
            vec![
                td(),
                embedded_picture(0, Av2Output::Implicit, 8, 3),
                embedded_picture(2, Av2Output::Implicit, 8, 5),
            ],
        )
        .unwrap();
        order.observe_unit(&pending, |i| 80 + 2 * i).unwrap();
        let switch = assemble(&mut a, vec![td(), open_or_switch(Kind::Switch, 0)]).unwrap();
        let batch = one_output(&mut order, &switch, 10).unwrap();
        // With M1 independent from M0, (8,2) is not restricted. The missing
        // (8,1) also prevents a successive release following (8,0).
        assert_eq!(
            batch.before,
            if transitive { vec![80, 82] } else { vec![80] }
        );
        assert!(batch.after.is_empty());
        let end = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
        assert_eq!(
            one_output(&mut order, &end, 90).unwrap().before,
            if transitive { vec![] } else { vec![82] }
        );
    }
}

#[test]
fn a_redisplay_still_requires_a_live_slot_and_derivation_requires_first_output() {
    let tip = include_bytes!("../data/avm-mlayer-tip.obu");
    let start = Av2ObuStream::decode_exact(&tip[..86]).unwrap();
    for (slot, expected) in [(6, "frame_to_show_map_idx"), (1, "derive_sef_order_hint")] {
        let mut a = Av2TemporalAssembler::default();
        assemble(&mut a, start.obus.clone()).unwrap();
        // M0 cannot predict from M1. Slot 1 is live and already shown.
        // Slot 6 is known empty. Both errors point at the original SEF.
        let raw = [2, 0x30, 0xc6 | (slot << 3)];
        let sef = Av2Obu::decode_exact(&raw[..]).unwrap();
        let error = assemble(&mut a, vec![td(), sef]).unwrap_err();
        assert!(matches!(
            error, Av2CodecError::FrameHeader { offset: 2, source }
                if matches!(*source, Av2CodecError::InvalidField { field, .. } if field == expected)
        ));
    }
    let mut a = Av2TemporalAssembler::default();
    assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    let hidden = picture(Kind::RegularTileGroup, 0, Av2Output::NotOutput, None);
    let sef = Av2Obu::decode_exact(&[2, 0x30, 0xd6][..]).unwrap();
    assemble(&mut a, vec![td(), hidden, sef.clone()]).unwrap();
    let error = assemble(&mut a, vec![td(), sef]).unwrap_err();
    assert!(matches!(
        error, Av2CodecError::FrameHeader { offset: 2, source }
            if matches!(*source, Av2CodecError::InvalidField { field: "derive_sef_order_hint", .. })
    ));
}

#[test]
fn repeated_explicit_sef_hint_is_rejected_before_publishing_the_tu() {
    let mut a = Av2TemporalAssembler::default();
    let start = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    let raw = &[1, 8, 3, 0x30, 0xc0, 0x04][..]; // slot 0, explicit hint 0
    let records = Av2ObuStream::decode_exact(raw).unwrap().obus;
    assert!(a.push(298, records[0].clone()).unwrap().is_none());
    assert!(a.push(300, records[1].clone()).unwrap().is_none());
    let err = a.push(304, td()).unwrap_err();
    assert!(matches!(
        err,
        Av2CodecError::Assembly {
            offset: 300,
            problem: Problem::OutputOrder { mlayer: 0, hint: 0 },
        }
    ));
    // The delimiter after the failed unit starts a clean recovery interval.
    a.push(306, seq()).unwrap();
    a.push(328, clk()).unwrap();
    let recovered = a.finish().unwrap().unwrap();
    assert!(!recovered.follows(&start.position()));

    // No preceding key or selected slot is known at this independent join.
    // The same syntax alone does not prove a repeated display.
    let mut joined = Av2TemporalAssembler::default();
    let unresolved = assemble(&mut joined, vec![td(), seq(), records[1].clone()]).unwrap();
    assert!(unresolved.frames()[0].info().missing_reference_history());
    assert!(
        Av2OutputOrder::default()
            .observe_unit(&unresolved, |i| i)
            .is_none()
    );
}

#[test]
fn duplicate_pending_hint_is_rejected_at_its_real_external_offset() {
    let mut a = Av2TemporalAssembler::default();
    a.assemble_external_unit(40, vec![seq(), clk()]).unwrap();
    a.assemble_external_unit(500, vec![regular()]).unwrap();
    let invalid = a.assemble_external_unit(1200, vec![show_slot(0, 2)]);
    assert!(matches!(
        invalid,
        Err(Av2CodecError::Assembly {
            offset: 1200,
            problem: Problem::OutputOrder { mlayer: 0, hint: 2 },
        })
    ));
}

#[test]
fn unavailable_history_in_one_stream_does_not_discard_another_streams_queue() {
    let mut a = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    let start = assemble(
        &mut a,
        vec![
            td(),
            in_extended_layer(seq(), 1),
            in_extended_layer(clk(), 1),
        ],
    )
    .unwrap();
    one_output(&mut order, &start, 0).unwrap();
    let pending = assemble(&mut a, vec![td(), in_extended_layer(regular(), 1)]).unwrap();
    one_output(&mut order, &pending, 2).unwrap();
    // X0 joined without its key. Neither its missing reference nor the
    // absence of X1 from this TU invalidates X1's pending reconstruction.
    let unknown = assemble(&mut a, vec![td(), seq(), show_slot(0, 0)]).unwrap();
    assert!(unknown.frames()[0].info().missing_reference_history());
    assert!(one_output(&mut order, &unknown, 3).is_none());
    let trigger = Av2Obu::decode_exact(&IVF[532..551]).unwrap();
    let mixed = assemble(
        &mut a,
        vec![td(), show_slot(0, 1), in_extended_layer(trigger, 1)],
    )
    .unwrap();
    let batch = order.observe_unit(&mixed, |i| 4 + i).unwrap();
    assert_eq!(batch.len(), 2);
    assert!(batch[0].before.is_empty() && batch[0].after.is_empty());
    assert!(batch[1].before.is_empty());
    assert_eq!(batch[1].after, [2]);
}

#[test]
fn the_same_reference_can_be_shown_at_a_different_explicit_hint() {
    let mut a = Av2TemporalAssembler::default();
    let start = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    // AVM v1.0.0 accepts this record and presents identical pixels twice.
    let records = Av2ObuStream::decode_exact(&[1, 8, 3, 0x30, 0xc0, 0x0c][..])
        .unwrap()
        .obus;
    let display = assemble(&mut a, records).unwrap();
    assert!(display.follows(&start.position()));
    assert_eq!(display.frames()[0].info().display_order_hint(), Some(1));
    let mut sources = Av2ReferenceSources::default();
    sources.observe(&start.frames()[0], true, 68);
    assert_eq!(
        sources.observe(&display.frames()[0], true, 300),
        Some(Av2FrameSources::ShowExisting(68))
    );
}

pub(super) fn svt_embedded_sequence(still: bool, count: u8) -> Av2Obu {
    let mut raw = embedded_sequence(true).encode_to_vec().unwrap();
    assert!((1..=3).contains(&count));
    assert_eq!(&raw[4..6], &[1, 0x46]);
    raw[4] |= u8::from(still) << 4;
    raw[5] = ((count - 1) << 5) | 6;
    assert_eq!(raw[9], 0x7c);
    raw[9] = 0x7e; // M2 can also depend directly on M0.
    Av2Obu::decode_exact(&raw[..]).unwrap()
}

pub(super) fn svt_embedded_key(m: u8) -> Av2Obu {
    // Insert the 3-bit explicit frame_to_refresh (slots 0, 5 and 6)
    // at bit 15, consuming three of the SVT key's five alignment bits.
    let mut payload = clk().payload().to_vec();
    let prefix = [
        [0xe6, 0x00, 0x02, 0x11, 0, 0],
        [0xe6, 0x01, 0x42, 0x11, 0, 0],
        [0xe6, 0x01, 0x82, 0x11, 0, 0],
    ];
    payload[..6].copy_from_slice(&prefix[usize::from(m)]);
    let header = Av2ObuHeader::try_new(Kind::ClosedLoopKey, 0, (m != 0).then_some((m, 0))).unwrap();
    Av2Obu::try_new(header, payload.into()).unwrap()
}

#[test]
fn svt_tiles_across_three_embedded_layers_use_the_last_m_as_the_successor_boundary() {
    // AVM v1.0.0 --all-layers presents six pictures for each vector. Its
    // first three hashes match the original SVT stream and the three keys
    // after the restart all match the original key. Tile bytes are unchanged.
    let sequence = svt_embedded_sequence(false, 3);
    let key = svt_embedded_key;
    for m in 0..=2 {
        let mut a = Av2TemporalAssembler::default();
        let mut order = Av2OutputOrder::default();
        let first = assemble(&mut a, vec![td(), sequence.clone(), key(0)]).unwrap();
        one_output(&mut order, &first, 0).unwrap();
        let pending = assemble(&mut a, vec![td(), regular()]).unwrap();
        one_output(&mut order, &pending, 20).unwrap();
        let mut current = Av2Obu::decode_exact(&IVF[532..551]).unwrap();
        if m != 0 {
            current = in_embedded_layer(current, m);
        }
        let unit = assemble(&mut a, vec![td(), current]).unwrap();
        let batch = one_output(&mut order, &unit, 10 + m).unwrap();
        assert!(batch.before.is_empty());
        assert_eq!(batch.after, if m == 2 { vec![20] } else { vec![] });
        let restart =
            assemble(&mut a, vec![td(), sequence.clone(), key(0), key(1), key(2)]).unwrap();
        let batch = order.observe_unit(&restart, |i| 30 + i as u8).unwrap();
        assert_eq!(batch.len(), 3);
        assert_eq!(batch[0].before, if m == 2 { vec![] } else { vec![20] });
        assert!(batch[0].after.is_empty());
        assert!(
            batch[1..]
                .iter()
                .all(|b| b.before.is_empty() && b.after.is_empty())
        );
    }
}

#[test]
fn prefix_limits_use_the_activated_sequence_and_report_the_original_obu() {
    let two = svt_embedded_sequence(false, 2);
    let key = svt_embedded_key(0);
    let header = two.sequence_header().unwrap();
    let pad = |t, m| {
        let header = Av2ObuHeader::try_new(Kind::Padding, t, Some((m, 0))).unwrap();
        Av2Obu::try_new(header, Bytes::new()).unwrap()
    };
    let mut assembler = Av2TemporalAssembler::default();
    for invalid in [
        pad(0, header.max_mlayer_id + 1),
        pad(header.max_tlayer_id + 1, 0),
    ] {
        // M0 and one other layer fit the count. Only the selected ID
        // limits make the earlier padding illegal.
        let start = td().encoded_len() + two.encoded_len();
        let error = assemble(
            &mut assembler,
            vec![td(), two.clone(), invalid, pad(0, 0), key.clone()],
        )
        .unwrap_err();
        assert_eq!(error.assembly_offset(), Some(start));
        assert!(matches!(
            error,
            Av2CodecError::Assembly {
                problem: Problem::LayerDependency,
                ..
            }
        ));
        // Failed selection must not add a layer to the next CVS.
        assemble(
            &mut assembler,
            vec![td(), two.clone(), pad(0, header.max_mlayer_id), key.clone()],
        )
        .unwrap();
    }
}

#[test]
fn every_obu_counts_toward_the_active_embedded_layer_limit() {
    let mut a = Av2TemporalAssembler::default();
    let one = svt_embedded_sequence(false, 1);
    let key = svt_embedded_key(0);
    let pad = |m| {
        in_embedded_layer(
            Av2Obu::try_new(Av2ObuHeader::new(Kind::Padding), Bytes::new()).unwrap(),
            m,
        )
    };
    let error = assemble(&mut a, vec![td(), one.clone(), key.clone(), pad(1)]).unwrap_err();
    assert_eq!(error.assembly_offset(), Some(243));
    assert!(matches!(
        error,
        Av2CodecError::Assembly {
            problem: Problem::LayerDependency,
            ..
        }
    ));
    // A frame's sequence selection validates the earlier OBUs as well.
    rejected(
        vec![td(), one.clone(), pad(1), key.clone()],
        Problem::LayerDependency,
    );
    assemble(&mut a, vec![td(), one.clone(), key.clone(), pad(0), pad(0)]).unwrap();
    let two = svt_embedded_sequence(false, 2);
    // An unselected sequence has no effect on the current CVS.
    assemble(
        &mut a,
        vec![td(), two, remap_sequence_id(one, 1), key, pad(1)],
    )
    .unwrap();
    let next = embedded_picture(1, Av2Output::Immediate, 1, 2);
    assemble(&mut a, vec![td(), next.clone(), pad(1)]).unwrap();
    let error = assemble(&mut a, vec![td(), pad(2), next]).unwrap_err();
    assert_eq!(error.assembly_offset(), Some(2));
}

#[test]
fn still_picture_allows_one_frame_per_cvs_in_each_stream() {
    let mut a = Av2TemporalAssembler::default();
    let still = svt_embedded_sequence(true, 3);
    let key = svt_embedded_key;
    let error = assemble(&mut a, vec![td(), still.clone(), key(0), key(1)]).unwrap_err();
    assert_eq!(error.assembly_offset(), Some(243));
    assert!(matches!(
        error,
        Av2CodecError::Assembly {
            problem: Problem::FrameOrder,
            ..
        }
    ));
    for _ in 0..2 {
        let unit = assemble(
            &mut a,
            vec![
                td(),
                still.clone(),
                key(0),
                in_extended_layer(still.clone(), 1),
                in_extended_layer(key(0), 1),
            ],
        )
        .unwrap();
        assert_eq!(unit.frames().len(), 2);
    }
    let unit = assemble(
        &mut a,
        vec![
            td(),
            svt_embedded_sequence(false, 3),
            remap_sequence_id(still, 1),
            key(0),
            key(1),
        ],
    )
    .unwrap();
    assert_eq!(unit.frames().len(), 2);
}

#[test]
fn a_dormant_still_sequence_does_not_constrain_the_avm_overlay() {
    let avm = include_bytes!("../data/avm-overlay.ivf");
    let mut records = Av2ObuStream::decode_exact(&avm[44..343]).unwrap().obus;
    let still = svt_embedded_sequence(true, 1);
    let unused = remap_sequence_id(still, 1);
    let first = records.iter().position(Av2Obu::starts_frame).unwrap();
    records.insert(first, unused);
    let ci = Av2Obu::decode_exact(&[3, 0x60, 0x60, 0x34][..]).unwrap();
    records.insert(first + 1, ci);
    let mut a = Av2TemporalAssembler::default();
    let unit = assemble(&mut a, records).unwrap();
    let [hidden, overlay] = unit.frames() else {
        panic!("AVM overlay pair")
    };
    assert_eq!(hidden.output(), Av2Output::NotOutput);
    assert_eq!(overlay.output(), Av2Output::Immediate);
    assert!(hidden.config().color().is_some());
    assert_eq!(hidden.config().color(), overlay.config().color());
    assert_eq!(overlay.info().reference_slots(), Some(&[0][..]));
    assert!(hidden.info().has_all_tiles() && overlay.info().has_all_tiles());
}

#[test]
fn a_cold_restricted_switch_can_prove_a_new_order_conflict() {
    for kind in [Kind::Switch, Kind::RasFrame] {
        let mut a = Av2TemporalAssembler::default();
        let mut order = Av2OutputOrder::default();
        let switch = assemble(&mut a, vec![td(), seq(), open_or_switch(kind, 0)]).unwrap();
        let cold = one_output(&mut order, &switch, 0).unwrap();
        assert!(cold.before.is_empty() && cold.after.is_empty());
        assert!(matches!(
            assemble(&mut a, vec![td(), show_slot(0, 1)]),
            Err(Av2CodecError::Assembly {
                offset: 2,
                problem: Problem::OutputOrder { mlayer: 0, hint: 1 },
            })
        ));
    }
}

#[test]
fn monotonic_streams_follow_coding_order_without_a_strictly_increasing_hint() {
    // AVM v1.0.0 displays 0, 2, 1 in coding order with the flag set.
    // Without it, the same final SEF violates §7.3.6.
    for monotonic in [false, true] {
        let mut a = Av2TemporalAssembler::default();
        let mut order = Av2OutputOrder::default();
        let sequence = if monotonic {
            set_inter_flag("monotonic_output_order_flag", true)
        } else {
            seq()
        };
        let key = assemble(&mut a, vec![td(), sequence, clk()]).unwrap();
        one_output(&mut order, &key, 0).unwrap();
        let first = assemble(&mut a, vec![td(), show_slot(0, 2)]).unwrap();
        one_output(&mut order, &first, 2).unwrap();
        let last = assemble(&mut a, vec![td(), show_slot(0, 1)]);
        if monotonic {
            let last = last.unwrap();
            let batch = one_output(&mut order, &last, 1).unwrap();
            assert!(batch.before.is_empty() && batch.after.is_empty());
            assert_eq!(last.frames()[0].output(), Av2Output::ShowExisting);
        } else {
            assert!(matches!(
                last,
                Err(Av2CodecError::Assembly {
                    offset: 2,
                    problem: Problem::OutputOrder { mlayer: 0, hint: 1 },
                })
            ));
        }
    }
}

#[test]
fn first_msdo_binds_pending_outputs_by_x_then_follows_the_logical_stream() {
    // §7.4.3. X1 and X2 become stream 0 and 1 respectively. A first
    // assignment is not a reassignment of a previous MSDO's stream 1.
    let data = include_bytes!("../data/avm-x-closed.obu");
    let operation = Av2Obu::decode_exact(&data[114..123]).unwrap();
    for x in [1, 2] {
        let mut assembler = Av2TemporalAssembler::default();
        let mut order = Av2OutputOrder::default();
        let first = assemble(
            &mut assembler,
            vec![
                td(),
                in_extended_layer(seq(), x),
                in_extended_layer(clk(), x),
            ],
        )
        .unwrap();
        order.observe_unit(&first, |_| 0).unwrap();
        let pending =
            assemble(&mut assembler, vec![td(), in_extended_layer(regular(), x)]).unwrap();
        order.observe_unit(&pending, |_| 1).unwrap();
        assert_eq!(order.clone().finish(), [1]);
        let mut branch = assembler.clone();
        let both = assemble(
            &mut branch,
            Av2ObuStream::decode_exact(&data[112..203]).unwrap().obus,
        )
        .unwrap();
        let releases = order.clone().observe_unit(&both, |i| i + 2).unwrap();
        assert_eq!(releases[usize::from(x - 1)].before, [1]);
        assert!(releases[usize::from(2 - x)].before.is_empty());

        // Only the peer starts a new CVS. A later MSDO exchanges the
        // physical labels. It must not cause a second numeric remapping.
        let key = |op: Av2Obu, layer| {
            vec![
                td(),
                op,
                in_extended_layer(seq(), layer),
                in_extended_layer(clk(), layer),
            ]
        };
        let mut replacement = Av2TemporalAssembler::default();
        let other = assemble(&mut replacement, key(operation.clone(), 3 - x)).unwrap();
        let mut switched = order.clone();
        assert!(
            switched.observe_reconfigured_unit(&other, |_| 2).unwrap()[0]
                .before
                .is_empty()
        );
        let own = assemble(&mut replacement, key(operation.clone(), x)).unwrap();
        assert_eq!(switched.observe_unit(&own, |_| 3).unwrap()[0].before, [1]);
        assert!(switched.finish().is_empty());

        let peer = assemble(&mut assembler, key(operation.clone(), 3 - x)).unwrap();
        assert_eq!(peer.successor_stream_id(x), Some(x - 1));
        assert_eq!(peer.successor_stream_id(0), None);
        assert!(
            order.observe_unit(&peer, |_| 2).unwrap()[0]
                .before
                .is_empty()
        );
        assert_eq!(order.clone().finish(), [1]);
        let shifted = assemble(&mut assembler, key(self::operation(false), x - 1)).unwrap();
        assert!(shifted.initial_stream_assignment().is_none());
        assert_eq!(shifted.successor_stream_id(x - 1), Some(x - 1));
        assert_eq!(order.observe_unit(&shifted, |_| 3).unwrap()[0].before, [1]);
        assert!(order.finish().is_empty());
    }
}

#[test]
fn first_msdo_does_not_borrow_an_unlisted_x_or_revive_a_failed_chain() {
    let data = include_bytes!("../data/avm-x-closed.obu");
    let next = || Av2ObuStream::decode_exact(&data[112..203]).unwrap().obus;
    let mut assembler = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    let first = assemble(&mut assembler, vec![td(), seq(), clk()]).unwrap();
    order.observe_unit(&first, |_| 0).unwrap();
    let delayed = assemble(&mut assembler, vec![td(), regular()]).unwrap();
    order.observe_unit(&delayed, |_| 1).unwrap();
    let mut failed = assembler.clone();
    let mut malformed = next();
    malformed.pop();
    assert!(assemble(&mut failed, malformed).is_err());
    let after_gap = assemble(&mut failed, next()).unwrap();
    assert!(after_gap.initial_stream_assignment().is_none());
    let mut broken = order.clone();
    broken.observe_unit(&after_gap, |i| i + 2).unwrap();
    assert!(broken.finish().is_empty());

    // Stream 0 is X1. X0's old pending picture cannot have been
    // triggered by this CLK, and is still owed at the complete end.
    let joint = assemble(&mut assembler, next()).unwrap();
    let out = order.observe_unit(&joint, |i| i + 2).unwrap();
    assert!(
        out.iter()
            .all(|event| event.before.is_empty() && event.after.is_empty())
    );
    assert_eq!(order.finish(), [1]);
}
