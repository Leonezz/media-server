//! Reference availability across temporal units and random-access points.

use super::*;

use codec_av2::frame::{
    Av2FrameSources::{References, ShowExisting},
    Av2ReferenceSources,
};

#[test]
fn reference_sources_keep_real_slot_order_and_report_gaps() {
    let units = assemble_fixture();
    let mut sources = Av2ReferenceSources::default();
    let first = &units[0].frames()[0];
    let second = &units[1].frames()[0];
    let third = &units[2].frames()[0];
    assert_eq!(sources.observe(first, true, 30), Some(References(vec![])));
    assert_eq!(
        sources.observe(second, true, 5),
        Some(References(vec![Some(30)]))
    );
    assert_eq!(
        sources.observe(third, true, 9),
        Some(References(vec![Some(30), Some(5)]))
    );

    sources.reset();
    assert_eq!(
        sources.observe(third, true, 9),
        Some(References(vec![None, None]))
    );
    sources.reset();
    assert_eq!(
        sources.observe(second, true, 5),
        Some(References(vec![None]))
    );
    assert_eq!(
        sources.observe(third, true, 9),
        Some(References(vec![None, Some(5)]))
    );

    let mut a = Av2TemporalAssembler::default();
    let implicit = assemble(&mut a, vec![td(), seq(), regular()]).unwrap();
    assert!(implicit.frames()[0].info().missing_reference_history());
    sources.reset();
    assert_eq!(sources.observe(&implicit.frames()[0], true, 1), None);
    let explicit = finish_inter(explicit_inter_header(0, 2, None));
    let joined = assemble(
        &mut Av2TemporalAssembler::default(),
        vec![td(), seq(), explicit],
    )
    .unwrap();
    assert!(joined.frames()[0].info().missing_reference_history());
    assert_eq!(
        sources.observe(&joined.frames()[0], true, 2),
        Some(References(vec![None]))
    );
}

pub(super) fn show_slot(slot: u8, hint: u8) -> Av2Obu {
    let mut bits = MsbBitWriter::new();
    bits.write_bits(2, 0b11).unwrap(); // MFH and sequence zero
    bits.write_bits(3, slot.into()).unwrap();
    bits.write_bit(false);
    bits.write_bits(7, hint.into()).unwrap();
    bits.write_bit(true);
    obu(Kind::RegularSef, bits)
}

#[test]
fn show_existing_resolves_before_overwrite_and_never_becomes_a_producer() {
    let mut a = Av2TemporalAssembler::default();
    let key = picture_at(Kind::ClosedLoopKey, 0, Av2Output::NotOutput, None, 0, 0);
    let show = group(Kind::RegularSef, 0xc6);
    let first = assemble(&mut a, vec![td(), seq(), key, show]).unwrap();
    let mut sources = Av2ReferenceSources::default();
    let mut state = Av2ReferenceState::default();
    let snapshot = sources.snapshot();
    assert_eq!(snapshot.restore(), state);
    assert_eq!(
        sources.observe(&first.frames()[0], true, String::from("key")),
        Some(References(vec![]))
    );
    state.observe(&first.frames()[0], true);
    assert_eq!(sources.snapshot().restore(), state);
    assert_eq!(
        sources.observe(&first.frames()[1], false, String::from("SEF")),
        Some(ShowExisting(String::from("key")))
    );
    state.observe(&first.frames()[1], false);
    assert_eq!(sources.snapshot().restore(), state);
    let replace = finish_inter(explicit_inter_header(0, 0, None));
    let next = assemble(&mut a, vec![td(), replace]).unwrap();
    assert_eq!(
        sources.observe(&next.frames()[0], true, String::from("inter")),
        Some(References(vec![Some(String::from("key"))]))
    );
    let again = assemble(&mut a, vec![td(), show_slot(0, 5)]).unwrap();
    assert_eq!(
        sources.observe(&again.frames()[0], true, String::from("repeat")),
        Some(ShowExisting(String::from("inter")))
    );
    sources.reset();
    assert_eq!(
        sources.observe(&again.frames()[0], true, String::new()),
        None
    );
    assert_eq!(snapshot.restore(), Av2ReferenceState::default());
}

#[test]
fn indexed_snapshots_are_immutable_across_checkpoints_and_restart() {
    let mut sources = Av2ReferenceSources::default();
    let mut state = Av2ReferenceState::default();
    let mut a = Av2TemporalAssembler::default();
    let key = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    let mut saved = Vec::new();
    let snapshot = sources.snapshot();
    let full_bytes = snapshot.heap_bytes();
    sources.observe(&key.frames()[0], true, 0);
    state.observe(&key.frames()[0], true);
    let mut full = 0;
    for i in 1..=79 {
        let picture = picture_at(
            Kind::RegularTileGroup,
            0,
            Av2Output::Immediate,
            None,
            i,
            i % 8,
        );
        let next = assemble(&mut a, vec![td(), picture]).unwrap();
        let snapshot = sources.snapshot();
        if snapshot.heap_bytes() == full_bytes {
            full += 1;
        }
        saved.push((snapshot, state.clone()));
        sources.observe(&next.frames()[0], true, i);
        state.observe(&next.frames()[0], true);
    }
    assert_eq!(full, 2);
    sources.reset();
    assert_eq!(sources.snapshot().restore(), Av2ReferenceState::default());
    for (snapshot, expected) in saved.into_iter().rev() {
        assert_eq!(snapshot.restore(), expected);
    }
}

fn open_key() -> Av2Obu {
    open_key_at(0)
}

pub(super) fn open_key_at(hint: u8) -> Av2Obu {
    let mut bits = MsbBitWriter::new();
    bits.write_bits(3, 0b111).unwrap(); // first group, MFH 0, sequence 0
    bits.write_bits(3, 0).unwrap(); // no long-term ID
    bits.write_bits(3, 0).unwrap(); // no long-term dependencies
    bits.write_bit(true); // implicit output
    bits.write_bit(false); // no size override
    bits.write_bits(7, hint.into()).unwrap();
    bits.write_bits(3, 0).unwrap(); // refresh slot 0
    bits.write_bits(3, 0).unwrap(); // screen content, intra BC, disable CDF
    intra_tools(&mut bits);
    bits.byte_align_zero();
    bits.write_bits(8, 0xb0).unwrap();
    obu(Kind::OpenLoopKey, bits)
}

#[test]
fn first_regular_after_open_access_discards_unknown_and_leading_slots() {
    let mut a = Av2TemporalAssembler::default();
    let open = assemble(&mut a, vec![td(), seq(), open_key()]).unwrap();
    assert_eq!(open.random_access(), Av2RandomAccess::OpenOrSwitch);
    assert_eq!(open.frames()[0].info().refresh_mask(), Some(1));
    let leading = |slot| {
        picture_at(
            Kind::LeadingTileGroup,
            0,
            Av2Output::Immediate,
            None,
            1,
            slot,
        )
    };
    let before = assemble(&mut a, vec![td(), leading(2)]).unwrap();
    let next = assemble(&mut a, vec![td(), regular()]).unwrap();
    let info = next.frames()[0].info();
    assert_eq!(info.reference_slots(), Some(&[0][..]));
    assert!(info.has_all_tiles());
    assert!(!info.missing_reference_history());
    let mut sources = Av2ReferenceSources::<u32>::default();
    let mut expected = Av2ReferenceState::default();
    for (unit, id, refs) in [
        (&open, 44, vec![]),
        (&before, 12, vec![]),
        (&next, 60, vec![Some(44)]),
    ] {
        assert_eq!(sources.snapshot().restore(), expected);
        assert_eq!(
            sources.observe(&unit.frames()[0], true, id),
            Some(References(refs))
        );
        expected.observe(&unit.frames()[0], true);
    }
    assert_eq!(sources.snapshot().restore(), expected);
    assert!(
        assemble(
            &mut a,
            vec![td(), finish_inter(explicit_inter_header(2, 3, None))]
        )
        .is_err()
    );

    let open = assemble(&mut a, vec![td(), seq(), open_key()]).unwrap();
    let mut state = Av2ReferenceState::default();
    state.observe(&open.frames()[0], true);
    let overwrite = leading(0);
    let trace = Av2FrameInfo::inspect_bytes_with(
        overwrite.payload().clone(),
        Av2FrameContext {
            header: overwrite.header(),
            sequence: open.frames()[0].config().sequence(),
            multi_frame: None,
            references: Some(&state),
            first_picture_in_tu: true,
        },
    );
    assert!(trace.parsed.is_err());
    assert_eq!(
        trace
            .tree
            .find_by_path("frame_header_info.parameters.frame_to_refresh")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
    assert!(assemble(&mut a, vec![td(), overwrite]).is_err());
}

fn ras_with_slot(id: u8, slot: u8) -> Av2Obu {
    let mut bits = MsbBitWriter::new();
    bits.write_bits(3, 0b111).unwrap();
    bits.write_bit(true); // restricted prediction
    bits.write_bits(3, 1).unwrap(); // one long-term dependency
    bits.write_bits(3, id.into()).unwrap();
    bits.write_bit(true); // immediate output, size override inferred
    bits.write_bits(7, 1).unwrap();
    bits.write_bits(3, 1).unwrap(); // one explicit reference
    bits.write_bits(3, slot.into()).unwrap();
    bits.write_bits(7, 127).unwrap();
    bits.write_bits(7, 95).unwrap();
    inter_tools(&mut bits, true);
    bits.byte_align_zero();
    bits.write_bits(8, 0xb0).unwrap();
    obu(Kind::RasFrame, bits)
}

#[test]
fn ras_retains_only_listed_long_term_slots_and_one_new_picture() {
    let mut a = Av2TemporalAssembler::default();
    let key = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    assert_eq!(key.frames()[0].info().long_term_id_plus_1, Some(1));
    let res = assemble(&mut a, vec![td(), seq(), ras_with_slot(0, 0)]).unwrap();
    assert_eq!(res.random_access(), Av2RandomAccess::OpenOrSwitch);
    let info = res.frames()[0].info();
    assert_eq!(info.refresh_mask(), Some(0xfe));
    assert_eq!(info.reference_slots(), Some(&[0][..]));
    assert!(info.has_all_tiles());

    let mut sources = Av2ReferenceSources::<u8>::default();
    let mut expected = Av2ReferenceState::default();
    sources.observe(&key.frames()[0], true, 74);
    expected.observe(&key.frames()[0], true);
    let before_ras = sources.snapshot();
    assert_eq!(before_ras.restore(), expected);
    assert_eq!(
        sources.observe(&res.frames()[0], true, 3),
        Some(References(vec![Some(74)]))
    );
    expected.observe(&res.frames()[0], true);
    assert_eq!(sources.snapshot().restore(), expected);
    for (slot, producer) in [(0, 74), (1, 3)] {
        let show = assemble(&mut a.clone(), vec![td(), show_slot(slot, 2)]).unwrap();
        assert_eq!(
            sources.clone().observe(&show.frames()[0], true, 4),
            Some(ShowExisting(producer))
        );
    }
    assert!(assemble(&mut a.clone(), vec![td(), show_slot(2, 2)]).is_err());

    let next = finish_inter(explicit_inter_header(1, 3, Some(0)));
    assert!(
        assemble(&mut a, vec![td(), next]).unwrap().frames()[0]
            .info()
            .has_all_tiles()
    );
    let nonexistent = finish_inter(explicit_inter_header(2, 3, None));
    assert!(assemble(&mut a, vec![td(), nonexistent]).is_err());

    for bad in [
        ras_with_slot(1, 0),
        ras_with_slot(7, 0),
        ras_with_slot(0, 1),
    ] {
        assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
        assert!(assemble(&mut a, vec![td(), seq(), bad]).is_err());
    }
}

fn global_from(slot: u8, default_model: bool) -> Av2Obu {
    let mut bits = MsbBitWriter::new();
    bits.write_bits(3, 0b111).unwrap(); // first group, sequence 0
    bits.write_bits(3, 0b110).unwrap(); // immediate inter, no size inheritance
    bits.write_bits(7, 2).unwrap();
    bits.write_bits(2, 0).unwrap(); // primary derived
    bits.write_bit(true);
    bits.write_bits(3, 3).unwrap(); // refresh slot 3
    bits.write_bit(true); // explicit map
    bits.write_bits(3, 1).unwrap();
    bits.write_bits(3, slot.into()).unwrap();
    bits.write_bit(false); // no MV prediction
    inter_tools(&mut bits, false);
    bits.write_bit(true); // global motion
    bits.write_bit(default_model); // our_ref ns(2)
    if slot != 0 {
        bits.write_bit(false); // not global for the unrestricted reference
    }
    bits.byte_align_zero();
    bits.write_bits(8, 0xb0).unwrap();
    obu(Kind::RegularTileGroup, bits)
}

#[test]
fn restricted_slots_cannot_supply_size_or_a_global_motion_predictor() {
    let sequence = enable_inter_flag("enable_global_motion");
    let mut a = Av2TemporalAssembler::default();
    let key = assemble(&mut a, vec![td(), sequence.clone(), clk()]).unwrap();
    let ras = assemble(&mut a, vec![td(), sequence.clone(), ras_with_slot(0, 0)]).unwrap();
    let mut state = Av2ReferenceState::default();
    state.observe(&key.frames()[0], true);
    state.observe(&ras.frames()[0], true);
    for (frame, path) in [
        (
            finish_inter(explicit_inter_header(0, 3, None)),
            "frame_header_info.parameters.size_reference[0].found_ref",
        ),
        // Slot 0 is restricted. Slot 1 is the RAS whose only saved predictor is restricted.
        (
            global_from(0, false),
            "frame_header_info.global_motion.our_ref",
        ),
        (
            global_from(1, false),
            "frame_header_info.global_motion.our_ref",
        ),
    ] {
        let ctx = Av2FrameContext {
            header: frame.header(),
            references: Some(&state),
            first_picture_in_tu: true,
            sequence: &sequence,
            multi_frame: None,
        };
        let report = Av2FrameInfo::inspect_bytes_with(frame.payload().clone(), ctx);
        assert!(report.parsed.is_err(), "{path}");
        assert_eq!(
            report.tree.find_by_path(path).unwrap().status,
            NodeStatus::Invalid,
            "{path}"
        );
        assert!(assemble(&mut a.clone(), vec![td(), frame]).is_err());
    }
    for slot in [0, 1] {
        let unit = assemble(&mut a.clone(), vec![td(), global_from(slot, true)]).unwrap();
        let info = unit.frames()[0].info();
        assert!(info.has_all_tiles());
        assert_eq!(info.global_motion.as_ref().unwrap().our_ref, 1);
    }
}

#[test]
fn open_key_with_long_term_ids_cannot_wrap_the_order_hint() {
    let mut a = Av2TemporalAssembler::default();
    let key = picture_at(Kind::ClosedLoopKey, 0, Av2Output::Immediate, None, 127, 0);
    let initial = assemble(&mut a, vec![td(), seq(), key]).unwrap();
    let mut state = Av2ReferenceState::default();
    state.observe(&initial.frames()[0], true);
    let open = open_key();
    let ctx = Av2FrameContext {
        header: open.header(),
        references: Some(&state),
        first_picture_in_tu: true,
        sequence: initial.frames()[0].config().sequence(),
        multi_frame: None,
    };
    let report = Av2FrameInfo::inspect_bytes_with(open.payload().clone(), ctx);
    assert!(report.parsed.is_err());
    assert_eq!(
        report
            .tree
            .find_by_path("frame_header_info.order_hint")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
    assert!(assemble(&mut a, vec![td(), seq(), open]).is_err());
}

#[test]
fn hidden_closed_key_can_supply_the_output_of_its_own_unit() {
    let key = picture(Kind::ClosedLoopKey, 0, Av2Output::NotOutput, None);
    let show = group(Kind::RegularSef, 0xc6); // slot 0, derive, stop bit
    let unit = assemble(
        &mut Av2TemporalAssembler::default(),
        vec![td(), seq(), key, show],
    )
    .unwrap();
    assert!(unit.is_closed_random_access());
    assert_eq!(unit.frames()[1].info().display_order_hint(), Some(4));
    assert_eq!(unit.display_size(), Some((128, 96)));
}

#[test]
fn only_applying_grain_requires_a_film_grain_model() {
    let sequence = new_layout(0xa5);
    let mut a = Av2TemporalAssembler::default();
    let unit = assemble(&mut a, vec![td(), sequence.clone(), clk()]).unwrap();
    assert!(unit.is_closed_random_access());
    let info = unit.frames()[0].info();
    assert_eq!(info.header_bits(), Some(43));
    assert_eq!(info.fgm_id, None);
    let key = clk();
    let mut src = MsbBitReader::new(key.payload());
    let mut bits = MsbBitWriter::new();
    for _ in 0..43 {
        bits.write_bit(src.read_bit().unwrap());
    }
    bits.write_bit(true);
    bits.write_bits(3, 5).unwrap();
    bits.write_bits(16, 0x1234).unwrap();
    bits.byte_align_zero();
    bits.write_bits(8, 0xb0).unwrap();
    let frame = obu(Kind::ClosedLoopKey, bits);
    let info = Av2FrameInfo::inspect_bytes_with(
        frame.payload().clone(),
        Av2FrameContext {
            header: frame.header(),
            references: None,
            first_picture_in_tu: true,
            sequence: &sequence,
            multi_frame: None,
        },
    )
    .parsed
    .unwrap();
    assert_eq!(info.fgm_id, Some(5));
    assert_eq!(info.grain_seed, Some(0x1234));
    assert!(matches!(
        assemble(&mut a, vec![td(), sequence, frame]),
        Err(Av2CodecError::Assembly {
            problem: Problem::MissingFilmGrain(5),
            ..
        })
    ));
}
