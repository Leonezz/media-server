use bytes::Bytes;
use codec_av2::{
    assembly::{
        Av2AssemblyError as Problem, Av2Output, Av2OutputOrder, Av2RandomAccess,
        Av2TemporalAssembler, Av2TemporalUnit,
    },
    errors::{Av2CodecError, Av2CodecResult},
    frame::{Av2Continuation, Av2FrameContext, Av2FrameInfo},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuStream, Av2ObuType as Kind},
};
use wire_codec::{
    BitHit, BitPos, BitRead, BitWrite, ByteReader, MsbBitReader, MsbBitWriter, NodeStatus,
    SyntaxValue, WireDecode, WireEncode, WireInspectWith,
};

// SVT-AV2 v0.1.0, two IVF records. Only their independently bounded Annex B
// payloads enter the codec. The container timestamps are deliberately unused.
const IVF: &[u8] = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");

fn assemble_fixture() -> Vec<Av2TemporalUnit> {
    let mut assembler = Av2TemporalAssembler::default();
    let mut units = Vec::new();
    for (mut offset, end) in [(44, 286), (298, 551)] {
        let input = Bytes::from_static(&IVF[offset..end]);
        let records = Av2ObuStream::decode_exact(input).unwrap().obus;
        for obu in records {
            let len = obu.encoded_len();
            if let Some(unit) = assembler.push(offset, obu).unwrap() {
                units.push(unit);
            }
            offset += len;
        }
        assert_eq!(offset, end);
    }
    units.push(assembler.finish().unwrap().unwrap());
    assert!(assembler.finish().unwrap().is_none());
    units
}

#[test]
fn two_ivf_records_contain_three_temporal_units_and_seven_obus() {
    let units = assemble_fixture();
    assert_eq!(units.len(), 3);
    let mut ranges = Vec::new();
    let expected = [
        (Av2Output::Immediate, 0, 242, 2..3),
        (Av2Output::Implicit, 2, 232, 1..2),
        (Av2Output::Immediate, 1, 21, 1..2),
    ];
    for (i, (unit, (output, hint, bytes, indices))) in units.iter().zip(expected).enumerate() {
        assert_eq!(unit.frames().len(), 1);
        let frame = &unit.frames()[0];
        assert_eq!(frame.output(), output);
        assert_eq!(frame.info().order_hint, Some(hint));
        assert_eq!(frame.obu_range(), indices);
        assert_eq!(unit.display_size(), Some((128, 96)));
        assert_eq!(unit.encoded_len(), bytes);
        assert_eq!(unit.is_closed_random_access(), i == 0);
        let cfg = unit.config().unwrap();
        assert_eq!(cfg.sequence_offset(), 46);
        assert!(cfg.multi_frame().is_none());
        assert!(cfg.same_decoder_config(units[0].config().unwrap()));
        assert!(cfg.retained_heap_bytes() > cfg.sequence().payload().len());
        assert!(unit.retained_heap_bytes() >= bytes + cfg.retained_heap_bytes());
        for record in unit.obus() {
            assert_eq!(record.obu.encode_to_vec().unwrap(), &IVF[record.range()]);
            ranges.push(record.range());
        }
    }
    assert_eq!(
        ranges,
        [
            44..46,
            46..68,
            68..286,
            298..300,
            300..530,
            530..532,
            532..551
        ]
    );
}

fn td() -> Av2Obu {
    Av2Obu::try_new(Av2ObuHeader::new(Kind::TemporalDelimiter), Bytes::new()).unwrap()
}

fn seq() -> Av2Obu {
    Av2Obu::decode_exact(&IVF[46..68]).unwrap()
}

fn clk() -> Av2Obu {
    Av2Obu::decode_exact(&IVF[68..286]).unwrap()
}

fn regular() -> Av2Obu {
    Av2Obu::decode_exact(&IVF[300..530]).unwrap()
}

fn obu(kind: Kind, bits: MsbBitWriter) -> Av2Obu {
    Av2Obu::try_new(Av2ObuHeader::new(kind), bits.into_bytes()).unwrap()
}

// Independent §5.18.2 prefixes for the SVT sequence. These short vectors test
// structural decisions, not entropy decoding. The unparsed suffix includes a stop.
fn picture(kind: Kind, mfh: u32, output: Av2Output, size: Option<(u16, u16)>) -> Av2Obu {
    picture_at(kind, mfh, output, size, 4, 2)
}

fn picture_at(
    kind: Kind,
    mfh: u32,
    output: Av2Output,
    size: Option<(u16, u16)>,
    hint: u8,
    slot: u8,
) -> Av2Obu {
    let mut bits = MsbBitWriter::new();
    bits.write_bit(true); // is_first_tile_group
    bits.write_uvlc(mfh).unwrap();
    if mfh == 0 {
        bits.write_uvlc(0).unwrap();
    }
    match kind {
        Kind::ClosedLoopKey => bits.write_bits(3, 1).unwrap(), // long_term_id_plus_1
        Kind::RegularTileGroup | Kind::LeadingTileGroup => bits.write_bit(false), // intra only
        _ => unreachable!(),
    }
    bits.write_bit(output == Av2Output::Immediate);
    if output != Av2Output::Immediate {
        bits.write_bit(output == Av2Output::Implicit);
    }
    bits.write_bit(size.is_some());
    bits.write_bits(7, hint.into()).unwrap(); // order_hint
    if kind != Kind::ClosedLoopKey {
        bits.write_bit(true); // has_refresh_frame_flags
        bits.write_bits(3, slot.into()).unwrap(); // frame_to_refresh
    }
    if let Some((width, height)) = size {
        bits.write_bits(7, u64::from(width - 1)).unwrap();
        bits.write_bits(7, u64::from(height - 1)).unwrap();
    }
    bits.write_bit(false); // screen content
    bits.write_bit(false); // intra block copy
    bits.write_bits(8, 124).unwrap(); // base quantizer
    if kind == Kind::ClosedLoopKey {
        bits.write_bits(3, 0).unwrap(); // no segmentation, QM or delta Q
        bits.write_bits(2, 0).unwrap(); // no Y filters, so no UV filter flags
        bits.write_bits(2, 0).unwrap(); // GDF and CDEF disabled
        bits.write_bits(4, 0).unwrap(); // RESTORE_NONE for Y, U and V
        bits.write_bit(false); // no CCSO
        bits.write_bit(false); // largest transform
        bits.write_bits(2, 0).unwrap(); // full transform set
        bits.byte_align_zero();
    }
    bits.write_bits(4, 0b1011).unwrap();
    obu(kind, bits)
}

fn mfh(width: u16, height: u16) -> Av2Obu {
    let mut bits = MsbBitWriter::new();
    bits.write_uvlc(0).unwrap(); // sequence 0
    bits.write_uvlc(0).unwrap(); // MFH 1
    bits.write_bit(true);
    bits.write_bits(4, 7).unwrap();
    bits.write_bits(4, 7).unwrap();
    bits.write_bits(8, u64::from(width - 1)).unwrap();
    bits.write_bits(8, u64::from(height - 1)).unwrap();
    bits.write_bit(false); // deblocking
    bits.write_bit(false); // segments
    bits.write_bit(false); // extension
    bits.write_bit(true); // stop
    obu(Kind::MultiFrameHeader, bits)
}

fn assemble(
    assembler: &mut Av2TemporalAssembler,
    records: Vec<Av2Obu>,
) -> Av2CodecResult<Av2TemporalUnit> {
    let mut offset = 0;
    for record in records {
        let size = record.encoded_len();
        assert!(assembler.push(offset, record)?.is_none());
        offset += size;
    }
    Ok(assembler.finish()?.unwrap())
}

fn rejected(records: Vec<Av2Obu>, expected: Problem) {
    let error = assemble(&mut Av2TemporalAssembler::default(), records).unwrap_err();
    assert!(
        matches!(error, Av2CodecError::Assembly { problem, .. } if problem == expected),
        "{error:?}"
    );
}

#[test]
fn svt_delayed_picture_needs_a_trigger_and_unbroken_history() {
    let units = assemble_fixture();
    let mut order = Av2OutputOrder::default();
    let empty = |out: codec_av2::assembly::Av2ImplicitOutputs<usize>| {
        assert!(out.before.is_empty() && out.after.is_empty());
    };
    empty(order.observe(&units[0], 0).unwrap());
    empty(order.observe(&units[1], 1).unwrap());
    let release = order.observe(&units[2], 2).unwrap();
    assert!(release.before.is_empty());
    assert_eq!(release.after, [1]);
    empty(order.observe(&units[0], 3).unwrap());
    empty(order.observe(&units[1], 4).unwrap());
    order.reset();
    assert!(order.observe(&units[2], 5).is_none());
    empty(order.observe(&units[0], 6).unwrap());
    empty(order.observe(&units[1], 7).unwrap());
    let restart = order.observe(&units[0], 8).unwrap();
    assert_eq!(restart.before, [7]);
    assert!(restart.after.is_empty());
}

fn ordered_picture(kind: Kind, output: Av2Output, hint: u8, slot: u8) -> Av2TemporalUnit {
    let body = picture_at(kind, 0, output, None, hint, slot);
    assemble(
        &mut Av2TemporalAssembler::default(),
        vec![td(), seq(), body],
    )
    .unwrap()
}

#[test]
fn implicit_output_stops_at_holes_and_releases_each_slot_once() {
    use Av2Output::{Immediate, Implicit};
    use Kind::{ClosedLoopKey, RegularTileGroup};
    let mut order = Av2OutputOrder::default();
    let mut step = |kind, output, hint, slot| {
        order
            .observe(&ordered_picture(kind, output, hint, slot), hint)
            .unwrap()
    };
    step(ClosedLoopKey, Immediate, 0, 0);
    step(RegularTileGroup, Implicit, 3, 3);
    step(RegularTileGroup, Implicit, 5, 4);
    let release = step(RegularTileGroup, Immediate, 2, 2);
    assert!(release.before.is_empty());
    assert_eq!(release.after, [3]);
    assert_eq!(step(RegularTileGroup, Immediate, 4, 2).after, [5]);
    assert!(step(ClosedLoopKey, Immediate, 0, 0).before.is_empty());
    step(RegularTileGroup, Implicit, 4, 4);
    step(RegularTileGroup, Implicit, 2, 2);
    let release = step(RegularTileGroup, Immediate, 5, 5);
    assert_eq!(release.before, [2, 4]);
    assert!(release.after.is_empty());
}

#[test]
fn implicit_output_survives_mfh_selection_but_not_lost_order_history() {
    let units = assemble_fixture();
    let mut order = Av2OutputOrder::default();
    order.observe(&units[0], 0).unwrap();
    let pending = ordered_picture(Kind::RegularTileGroup, Av2Output::Implicit, 2, 2);
    order.observe(&pending, 1).unwrap();
    let next = picture_at(Kind::RegularTileGroup, 1, Av2Output::Immediate, None, 1, 1);
    let changed = assemble(
        &mut Av2TemporalAssembler::default(),
        vec![td(), seq(), mfh(64, 48), next],
    )
    .unwrap();
    assert!(
        !units[0]
            .config()
            .unwrap()
            .same_decoder_config(changed.config().unwrap())
    );
    assert_eq!(order.observe(&changed, 2).unwrap().after, [1]);

    // Duplicate hints in the same output layer cannot prove two displays.
    order.observe(&units[0], 3).unwrap();
    order.observe(&pending, 4).unwrap();
    let duplicate = ordered_picture(Kind::RegularTileGroup, Av2Output::Implicit, 2, 5);
    assert!(order.observe(&duplicate, 5).is_none());
    assert!(order.observe(&units[2], 6).is_none());
    order.observe(&units[0], 7).unwrap();
    order.observe(&units[1], 8).unwrap();
    order.observe(&units[2], 9).unwrap();
    assert!(order.observe(&units[2], 10).is_none());
}

#[test]
fn implicit_output_expands_wrapped_hints_and_flushes_before_overwrite() {
    use Av2Output::{Immediate, Implicit};
    use Kind::{ClosedLoopKey, RegularTileGroup};
    let mut order = Av2OutputOrder::default();
    let mut step = |kind, output, hint, slot| {
        order
            .observe(&ordered_picture(kind, output, hint, slot), hint)
            .unwrap()
    };
    step(ClosedLoopKey, Immediate, 126, 0);
    step(RegularTileGroup, Implicit, 0, 3);
    let release = step(RegularTileGroup, Immediate, 127, 2);
    assert!(release.before.is_empty());
    assert_eq!(release.after, [0]);
    step(ClosedLoopKey, Immediate, 0, 0);
    step(RegularTileGroup, Implicit, 2, 4);
    step(RegularTileGroup, Implicit, 3, 5);
    let release = step(RegularTileGroup, Implicit, 6, 4);
    assert_eq!(release.before, [2, 3]);
    assert!(release.after.is_empty());
    assert_eq!(step(ClosedLoopKey, Immediate, 0, 0).before, [6]);
}

#[test]
fn no_delimiter_or_borrowed_parameter_is_a_complete_unit() {
    rejected(vec![seq(), clk()], Problem::MissingDelimiter);
    rejected(vec![td()], Problem::MissingOutput);
    rejected(vec![td(), seq()], Problem::MissingOutput);
    rejected(vec![td(), clk()], Problem::MissingSequence(0));
    rejected(vec![td(), mfh(64, 64), clk()], Problem::MissingSequence(0));
    rejected(vec![td(), seq(), clk(), regular()], Problem::FrameOrder);
    rejected(vec![td(), seq(), clk(), seq()], Problem::ObuOrder);
    rejected(
        vec![td(), seq(), mfh(129, 32), clk()],
        Problem::MultiFrameSize,
    );
    rejected(
        vec![
            td(),
            seq(),
            picture(Kind::ClosedLoopKey, 1, Av2Output::Immediate, None),
        ],
        Problem::MissingMultiFrame(1),
    );
    rejected(
        vec![
            td(),
            seq(),
            picture(Kind::RegularTileGroup, 0, Av2Output::NotOutput, None),
        ],
        Problem::MissingOutput,
    );
}

#[test]
fn mfh_activation_and_size_override_do_not_mutate_old_snapshots() {
    let mut a = Av2TemporalAssembler::default();
    let key = picture(Kind::ClosedLoopKey, 1, Av2Output::Immediate, None);
    let first = assemble(&mut a, vec![td(), seq(), mfh(64, 48), key.clone()]).unwrap();
    assert!(first.is_closed_random_access());
    assert_eq!(first.display_size(), Some((64, 48)));
    let cfg = first.config().unwrap();
    assert_eq!(cfg.sequence_offset(), 2);
    assert_eq!(cfg.multi_frame_offset(), Some(24));
    let next = picture(Kind::RegularTileGroup, 1, Av2Output::Immediate, None);
    let second = assemble(&mut a, vec![td(), next.clone()]).unwrap();
    assert!(cfg.same_decoder_config(second.config().unwrap()));
    assert_eq!(second.display_size(), Some((64, 48)));
    let third = assemble(&mut a, vec![td(), mfh(60, 40), next.clone()]).unwrap();
    assert_eq!(third.display_size(), Some((60, 40)));
    assert!(!cfg.same_decoder_config(third.config().unwrap()));
    let smaller = picture(
        Kind::RegularTileGroup,
        1,
        Av2Output::Immediate,
        Some((32, 24)),
    );
    let fourth = assemble(&mut a, vec![td(), smaller]).unwrap();
    assert_eq!(fourth.display_size(), Some((32, 24)));
    assert!(
        third
            .config()
            .unwrap()
            .same_decoder_config(fourth.config().unwrap())
    );
    assert_eq!(first.display_size(), Some((64, 48)));
    // A CLK cannot inherit an MFH from an earlier random-access interval.
    assert!(matches!(
        assemble(&mut a, vec![td(), seq(), key]),
        Err(Av2CodecError::Assembly {
            problem: Problem::MissingMultiFrame(1),
            ..
        })
    ));
    assert!(assemble(&mut a, vec![td(), next]).is_err());
}

#[test]
fn hidden_picture_and_show_existing_are_distinct_decisions() {
    // cur_mfh_id 0, sequence 0, reference 2, derive_sef_order_hint, trailing_one_bit.
    let sef = Av2Obu::try_new(
        Av2ObuHeader::new(Kind::RegularSef),
        Bytes::from_static(&[0xd6]),
    )
    .unwrap();
    let hidden = picture(Kind::RegularTileGroup, 0, Av2Output::NotOutput, None);
    let mut a = Av2TemporalAssembler::default();
    let tu = assemble(&mut a, vec![td(), seq(), hidden.clone(), sef]).unwrap();
    assert_eq!(tu.frames().len(), 2);
    assert_eq!(tu.frames()[0].output(), Av2Output::NotOutput);
    assert_eq!(tu.frames()[1].output(), Av2Output::ShowExisting);
    assert_eq!(tu.frames()[1].info().frame_to_show_map_idx, Some(2));
    assert_eq!(tu.display_size(), None);
    assert!(!tu.is_closed_random_access());
    let output = picture(Kind::RegularTileGroup, 1, Av2Output::Immediate, None);
    let mixed = assemble(&mut a, vec![td(), hidden, mfh(48, 40), output]).unwrap();
    assert_eq!(mixed.display_size(), Some((48, 40)));
    assert!(mixed.config().is_none());
    assert_eq!(mixed.frames()[0].obu_range(), 1..2);
    assert_eq!(mixed.frames()[1].obu_range(), 3..4);
}

#[test]
fn a_bad_unit_clears_history_but_keeps_the_next_delimiter() {
    let mut a = Av2TemporalAssembler::default();
    assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    assert!(a.push(500, td()).unwrap().is_none());
    assert!(a.push(502, td()).is_err());
    assert!(a.push(505, regular()).unwrap().is_none());
    assert!(matches!(
        a.finish(),
        Err(Av2CodecError::Assembly {
            offset: 505,
            problem: Problem::MissingSequence(0)
        })
    ));
    assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    a.reset();
    assert!(assemble(&mut a, vec![td(), regular()]).is_err());
}

#[test]
fn source_and_assembly_limits_precede_allocation_and_do_not_synthesize_a_frame() {
    let mut a = Av2TemporalAssembler::default();
    assert!(a.push(usize::MAX, td()).is_err());
    assert!(a.push(2, td()).unwrap().is_none());
    assert!(a.push(3, seq()).is_err());
    let mut raw = seq().payload().to_vec();
    raw.resize(Av2TemporalAssembler::MAX_PARAMETER_BYTES, 0);
    let padded = Av2Obu::try_new(Av2ObuHeader::new(Kind::SequenceHeader), raw.into()).unwrap();
    rejected(vec![td(), padded], Problem::ParameterLimit);
    let padding = Av2Obu::try_new(Av2ObuHeader::new(Kind::Padding), Bytes::new()).unwrap();
    a.push(0, td()).unwrap();
    for i in 1..Av2TemporalAssembler::MAX_UNIT_OBUS {
        a.push(i * 2, padding.clone()).unwrap();
    }
    assert!(matches!(
        a.push(Av2TemporalAssembler::MAX_UNIT_OBUS * 2, padding),
        Err(Av2CodecError::Assembly {
            problem: Problem::UnitLimit,
            ..
        })
    ));
    assert!(a.finish().unwrap().is_none());
}

#[test]
fn contextual_fields_cover_exact_bits_and_share_all_failure_paths() {
    let seq = seq();
    let key = clk();
    let ctx = Av2FrameContext {
        kind: key.header().obu_type,
        sequence: &seq,
        multi_frame: None,
    };
    let payload = key.payload().clone();
    let report = Av2FrameInfo::inspect_bytes_with(payload.clone(), ctx);
    let parsed = report.parsed.unwrap();
    assert_eq!(&parsed, assemble_fixture()[0].frames()[0].info());
    assert_eq!(parsed.tile_group_payload, Some(6..payload.len()));
    let mode = report
        .tree
        .find_by_path("frame_header_info.key_frame_tail.tx_mode_select")
        .unwrap();
    assert_eq!(mode.value_info().unwrap().label, "TX_MODE_LARGEST");
    let set = report
        .tree
        .find_by_path("frame_header_info.key_frame_tail.reduced_tx_set")
        .unwrap();
    assert_eq!(set.value_info().unwrap().label, "Full set");
    assert!(set.desc.semantics.values.unwrap().lookup(4).is_none());
    assert_eq!(
        parsed
            .key_frame_tail
            .unwrap()
            .deblocking
            .unwrap()
            .apply_deblocking_filter,
        [true, false, false, false]
    );
    for (path, lo, hi, value) in [
        (
            "frame_header_info.long_term_id_plus_1",
            3,
            6,
            SyntaxValue::UInt(1),
        ),
        (
            "frame_header_info.immediate_output_frame",
            6,
            7,
            SyntaxValue::Bool(true),
        ),
        (
            "frame_header_info.frame_size_override_flag",
            7,
            8,
            SyntaxValue::Bool(false),
        ),
        ("frame_header_info.order_hint", 8, 15, SyntaxValue::UInt(0)),
        (
            "frame_header_info.intra.allow_screen_content_tools",
            15,
            16,
            SyntaxValue::Bool(false),
        ),
        (
            "frame_header_info.intra.allow_intrabc",
            16,
            17,
            SyntaxValue::Bool(false),
        ),
        (
            "frame_header_info.intra.base_q_idx",
            17,
            25,
            SyntaxValue::UInt(33),
        ),
        (
            "frame_header_info.key_frame_tail.segmentation_enabled",
            25,
            26,
            SyntaxValue::Bool(false),
        ),
        (
            "frame_header_info.key_frame_tail.using_qmatrix",
            26,
            27,
            SyntaxValue::Bool(false),
        ),
        (
            "frame_header_info.key_frame_tail.delta_q_present",
            27,
            28,
            SyntaxValue::Bool(false),
        ),
        (
            "frame_header_info.key_frame_tail.tx_mode_select",
            40,
            41,
            SyntaxValue::Bool(false),
        ),
        (
            "frame_header_info.key_frame_tail.reduced_tx_set",
            41,
            43,
            SyntaxValue::UInt(0),
        ),
        (
            "frame_header_info.key_frame_tail.alignment[4].zero_bit",
            47,
            48,
            SyntaxValue::Bool(false),
        ),
    ] {
        let field = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path}"));
        assert_eq!(field.value, value);
        assert_eq!(field.span.start, BitPos::from_total_bits(0, lo));
        assert_eq!(field.span.end, BitPos::from_total_bits(0, hi));
        for bit in lo..hi {
            assert_eq!(
                report.tree.node_at_bit(BitPos::from_total_bits(0, bit)),
                BitHit::Node(field.id)
            );
        }
    }
    assert_eq!(
        report.tree.root().unwrap().span.end,
        BitPos::from_byte(payload.len())
    );
    for parent in &report.tree.nodes {
        assert_eq!(parent.status, NodeStatus::Ok);
        let mut end = parent.span.start;
        for node in report
            .tree
            .nodes
            .iter()
            .filter(|node| node.parent == Some(parent.id) && node.span.effective_bits != 0)
        {
            assert_eq!(end, node.span.start);
            end = node.span.end;
        }
        if end != parent.span.start {
            assert_eq!(end, parent.span.end);
        }
    }
    for n in 0..=payload.len() {
        let bytes = payload.slice(..n);
        let mut plain = ByteReader::new(bytes.clone());
        let result = Av2FrameInfo::decode_wire_with(&mut plain, ctx);
        let (inspected, rest) = Av2FrameInfo::inspect_prefix_with(bytes, ctx);
        assert_eq!(plain.remaining(), rest.len());
        assert_eq!(
            result.map_err(|e| e.to_string()),
            inspected.parsed.map_err(|e| e.to_string())
        );
    }
    let too_high = picture(Kind::ClosedLoopKey, 0, Av2Output::Immediate, Some((64, 97)));
    let report = Av2FrameInfo::inspect_bytes_with(too_high.payload().clone(), ctx);
    assert!(report.parsed.is_err());
    assert_eq!(
        report
            .tree
            .find_by_path("frame_header_info.parameters.frame_height_minus_1")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
}

fn new_layout(byte: u8) -> Av2Obu {
    let mut raw = seq().payload().to_vec();
    // Last byte of this sequence is tile_info_present, allow_change, uniform,
    // column/row increments, film_grain_present, extension, trailing_one.
    assert_eq!(raw.pop(), Some(0xa1));
    raw.push(byte);
    Av2Obu::try_new(Av2ObuHeader::new(Kind::SequenceHeader), raw.into()).unwrap()
}

fn group(kind: Kind, raw: u8) -> Av2Obu {
    Av2Obu::try_new(Av2ObuHeader::new(kind), Bytes::from(vec![raw])).unwrap()
}

#[test]
fn continuation_groups_belong_to_the_same_picture_and_keep_source_positions() {
    let mut a = Av2TemporalAssembler::default();
    let padding = Av2Obu::try_new(Av2ObuHeader::new(Kind::Padding), Bytes::new()).unwrap();
    let tail = group(Kind::ClosedLoopKey, 0x39); // 00, present, start=1, end=1
    let two_columns = new_layout(0xb1);
    let unit = assemble(
        &mut a,
        vec![td(), two_columns.clone(), clk(), padding, tail.clone()],
    )
    .unwrap();
    assert_eq!(unit.frames().len(), 1);
    assert_eq!(unit.random_access(), Av2RandomAccess::RequiresContext);
    let frame = &unit.frames()[0];
    assert_eq!(frame.obu_range(), 2..5);
    let grid = frame.tile_grid().unwrap();
    assert_eq!((grid.columns(), grid.rows()), (2, 1));
    let [(index, Some(extent))] = frame.continuations() else {
        panic!("missing tile range")
    };
    assert_eq!((*index, extent.tg_start, extent.tg_end), (4, 1, 1));
    let ctx = (Kind::ClosedLoopKey, grid);
    let report = Av2Continuation::inspect_bytes_with(tail.payload().clone(), ctx);
    assert_eq!(&report.parsed.unwrap(), extent);
    let start = report.tree.find_by_path("tile_group_obu.tg_start").unwrap();
    assert_eq!(start.span.start, BitPos::from_total_bits(0, 3));
    assert_eq!(start.span.end, BitPos::from_total_bits(0, 4));
    assert_eq!(
        report.tree.node_at_bit(start.span.start),
        BitHit::Node(start.id)
    );
    rejected(vec![td(), seq(), clk(), tail.clone()], Problem::TileRange);
    rejected(
        vec![td(), two_columns.clone(), tail.clone()],
        Problem::OrphanContinuation,
    );
    rejected(
        vec![
            td(),
            two_columns.clone(),
            clk(),
            group(Kind::RegularTileGroup, 0x39),
        ],
        Problem::OrphanContinuation,
    );
    rejected(
        vec![td(), two_columns.clone(), clk(), tail.clone(), tail.clone()],
        Problem::TileRange,
    );
    let layer = Av2ObuHeader::try_new(Kind::ClosedLoopKey, 0, Some((1, 0))).unwrap();
    let wrong = Av2Obu::try_new(layer, tail.payload().clone()).unwrap();
    rejected(
        vec![td(), two_columns, clk(), wrong],
        Problem::OrphanContinuation,
    );
    for (byte, field) in [
        (0x10, "tile_start_and_end_present_flag"),
        (0x29, "tg_start"),
        (0x31, "tg_end"),
    ] {
        let bytes = Bytes::from(vec![byte]);
        let mut plain = ByteReader::new(bytes.clone());
        let report = Av2Continuation::inspect_bytes_with(bytes, ctx);
        assert_eq!(
            Av2Continuation::decode_wire_with(&mut plain, ctx)
                .unwrap_err()
                .to_string(),
            report.parsed.unwrap_err().to_string()
        );
        assert_eq!(
            report
                .tree
                .find_by_path(&format!("tile_group_obu.{field}"))
                .unwrap()
                .status,
            NodeStatus::Invalid
        );
    }
}

#[test]
fn known_tile_ranges_cannot_skip_or_truncate_the_end() {
    let first = group(Kind::ClosedLoopKey, 0x2b); // start 1, end 1
    let last = group(Kind::ClosedLoopKey, 0x37); // start 2, end 3
    let gap = group(Kind::ClosedLoopKey, 0x3f); // start 3, end 3
    let seq = new_layout(0xb9);
    let mut a = Av2TemporalAssembler::default();
    let unit = assemble(&mut a, vec![td(), seq.clone(), clk(), first.clone(), last]).unwrap();
    assert_eq!(unit.frames()[0].continuations().len(), 2);
    rejected(
        vec![td(), seq.clone(), clk(), first.clone()],
        Problem::TileRange,
    );
    rejected(vec![td(), seq, clk(), first, gap], Problem::TileRange);
}

fn copied_header(change_hint: bool) -> Av2Obu {
    let mut b = MsbBitWriter::new();
    b.write_bit(false);
    b.write_bit(true);
    let key = clk();
    let mut original = MsbBitReader::new(key.payload());
    assert!(original.read_bit().unwrap()); // existing is_first_tile_group
    for i in 1..key.payload().len() * 8 {
        let value = original.read_bit().unwrap();
        b.write_bit(value ^ (change_hint && i == 14));
    }
    obu(Kind::ClosedLoopKey, b)
}

#[test]
fn copied_header_is_compared_through_the_last_resolved_field() {
    let seq = new_layout(0xb1);
    let unit = assemble(
        &mut Av2TemporalAssembler::default(),
        vec![td(), seq.clone(), clk(), copied_header(false)],
    )
    .unwrap();
    assert_eq!(unit.frames().len(), 1);
    assert_eq!(unit.frames()[0].continuations(), &[(3, None)]);
    assert_eq!(unit.random_access(), Av2RandomAccess::RequiresContext);
    rejected(
        vec![td(), seq, clk(), copied_header(true)],
        Problem::HeaderCopyMismatch,
    );
}

fn with_sequence_id(id: u32) -> Av2Obu {
    remap_sequence_id(seq(), id)
}

fn remap_sequence_id(s: Av2Obu, id: u32) -> Av2Obu {
    let mut reader = MsbBitReader::new(s.payload());
    assert_eq!(reader.read_uvlc().unwrap(), 0);
    let mut bits = MsbBitWriter::new();
    bits.write_uvlc(id).unwrap();
    while reader.has_bits(1) {
        bits.write_bit(reader.read_bit().unwrap());
    }
    obu(Kind::SequenceHeader, bits)
}

#[test]
fn sequence_activation_is_reference_driven_and_locked_until_a_new_clk() {
    let mut a = Av2TemporalAssembler::default();
    let one = with_sequence_id(1);
    let old = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    let same = assemble(&mut a, vec![td(), one.clone(), seq(), regular()]).unwrap();
    assert!(
        same.config()
            .unwrap()
            .same_decoder_config(old.config().unwrap())
    );
    assert_ne!(
        same.config().unwrap().sequence_offset(),
        old.config().unwrap().sequence_offset()
    );
    let mut b = MsbBitWriter::new();
    b.write_bit(true);
    b.write_uvlc(0).unwrap();
    b.write_uvlc(1).unwrap();
    b.write_bit(true);
    let wrong = obu(Kind::RegularTileGroup, b);
    assert!(matches!(
        assemble(&mut a, vec![td(), wrong]),
        Err(Av2CodecError::Assembly {
            problem: Problem::SequenceChange,
            ..
        })
    ));
    assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    assert!(matches!(
        assemble(&mut a, vec![td(), new_layout(0xb1), regular()]),
        Err(Av2CodecError::Assembly {
            problem: Problem::SequenceChange,
            ..
        })
    ));
    assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    let switched = assemble(&mut a, vec![td(), new_layout(0xb1), clk()]).unwrap();
    assert!(
        !switched
            .config()
            .unwrap()
            .same_decoder_config(old.config().unwrap())
    );
    let x = Av2ObuHeader::try_new(Kind::RegularTileGroup, 0, Some((0, 1))).unwrap();
    let other = Av2Obu::try_new(x, regular().payload().clone()).unwrap();
    assert!(matches!(
        assemble(&mut a, vec![td(), other]),
        Err(Av2CodecError::Assembly {
            problem: Problem::MissingSequence(0),
            ..
        })
    ));
    let t = Av2ObuHeader::try_new(Kind::RegularTileGroup, 1, None).unwrap();
    let upper = Av2Obu::try_new(t, regular().payload().clone()).unwrap();
    rejected(vec![td(), seq(), upper], Problem::LayerDependency);
}

#[test]
fn explicit_boundary_has_no_synthetic_delimiter_or_config_bytes() {
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(46, &[seq()]).unwrap();
    let unit = a.assemble_external_unit(68, vec![clk()]).unwrap();
    assert!(!unit.has_explicit_delimiter());
    assert_eq!(unit.encoded_len(), 218);
    assert_eq!(unit.obus().len(), 1);
    assert_eq!(unit.obus()[0].range(), 68..286);
    assert_eq!(unit.frames()[0].obu_range(), 0..1);
    assert_eq!(unit.config().unwrap().sequence_offset(), 46);
    assert!(unit.is_closed_random_access());
    assert_eq!(unit.display_size(), Some((128, 96)));
    let second = a.assemble_external_unit(300, vec![regular()]).unwrap();
    assert_eq!(second.obus()[0].range(), 300..530);
    assert_eq!(second.config().unwrap().sequence_offset(), 46);
    assert!(
        unit.config()
            .unwrap()
            .same_decoder_config(second.config().unwrap())
    );
    assert!(assemble_fixture()[0].has_explicit_delimiter());
    let mut in_band = Av2TemporalAssembler::default();
    let inline = in_band
        .assemble_external_unit(46, vec![seq(), clk()])
        .unwrap();
    assert_eq!(inline.frames()[0].obu_range(), 1..2);
    assert_eq!(inline.obus()[0].range(), 46..68);
    assert_eq!(inline.config().unwrap().sequence_offset(), 46);
}

#[test]
fn external_snapshots_survive_sample_errors_but_never_configuration_changes() {
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(400, &[seq(), mfh(64, 48)])
        .unwrap();
    let key = picture(Kind::ClosedLoopKey, 1, Av2Output::Immediate, None);
    let first = a.assemble_external_unit(804, vec![key.clone()]).unwrap();
    assert_eq!(first.config().unwrap().multi_frame_offset(), Some(422));
    assert_eq!(first.display_size(), Some((64, 48)));
    let next = picture(Kind::RegularTileGroup, 1, Av2Output::Immediate, None);
    let replaced = a
        .assemble_external_unit(904, vec![mfh(32, 16), next.clone()])
        .unwrap();
    assert_eq!(replaced.display_size(), Some((32, 16)));
    assert_eq!(replaced.config().unwrap().multi_frame_offset(), Some(904));
    assert!(
        a.assemble_external_unit(1004, vec![next.clone(), next.clone()])
            .is_err()
    );
    let recovered = a.assemble_external_unit(1104, vec![key.clone()]).unwrap();
    assert_eq!(recovered.display_size(), Some((64, 48)));
    a.install_external_parameters(1400, &[seq()]).unwrap();
    assert!(matches!(
        a.assemble_external_unit(1500, vec![key]),
        Err(Av2CodecError::Assembly {
            problem: Problem::MissingMultiFrame(1),
            ..
        })
    ));
    assert!(a.install_external_parameters(1600, &[clk()]).is_err());
    assert!(a.assemble_external_unit(1700, vec![clk()]).is_err());
    a.install_external_parameters(1800, &[seq()]).unwrap();
    a.install_external_parameters(0, &[]).unwrap();
    assert!(a.assemble_external_unit(1900, vec![clk()]).is_err());
    a.install_external_parameters(2000, &[seq()]).unwrap();
    a.reset();
    assert!(a.assemble_external_unit(2100, vec![clk()]).is_err());
}

#[test]
fn explicit_boundary_rejects_partial_mixed_and_multiple_units() {
    let mut a = Av2TemporalAssembler::default();
    assert!(a.install_external_parameters(usize::MAX, &[seq()]).is_err());
    a.install_external_parameters(2, &[seq()]).unwrap();
    for obus in [
        Vec::new(),
        vec![td(), clk()],
        vec![seq()],
        vec![regular(), td(), regular()],
        vec![regular(), regular()],
        vec![mfh(64, 64)],
        vec![group(Kind::RegularTileGroup, 0x39)],
        vec![picture(
            Kind::RegularTileGroup,
            0,
            Av2Output::NotOutput,
            None,
        )],
    ] {
        assert!(a.assemble_external_unit(42, obus).is_err());
    }
    assert!(a.assemble_external_unit(usize::MAX, vec![clk()]).is_err());
    assert!(a.assemble_external_unit(42, vec![clk()]).is_ok());
    a.push(100, td()).unwrap();
    assert!(a.assemble_external_unit(102, vec![clk()]).is_err());
    assert!(a.install_external_parameters(2, &[seq()]).is_err());
    a.push(102, clk()).unwrap();
    assert!(a.finish().unwrap().unwrap().has_explicit_delimiter());
}

fn open_or_switch(kind: Kind, mfh: u32) -> Av2Obu {
    let mut bits = MsbBitWriter::new();
    bits.write_bit(true);
    bits.write_uvlc(mfh).unwrap();
    if mfh == 0 {
        bits.write_uvlc(0).unwrap();
    }
    if kind == Kind::OpenLoopKey {
        bits.write_bits(3, 1).unwrap(); // long_term_id_plus_1
        bits.write_bits(3, 1).unwrap(); // one long-term reference
        bits.write_bits(3, 3).unwrap();
        bits.write_bit(true); // implicit output, immediate is inferred false
        bits.write_bit(false); // no size override
        bits.write_bits(7, 2).unwrap();
        bits.write_bits(3, 0).unwrap(); // frame_to_refresh
        bits.write_bits(2, 0).unwrap(); // screen content, intra block copy
        bits.write_bits(8, 120).unwrap();
    } else {
        bits.write_bit(true); // restricted prediction
        if kind == Kind::RasFrame {
            bits.write_bits(3, 0).unwrap(); // no long-term references
        }
        bits.write_bit(true); // immediate output, size override is inferred
        bits.write_bits(7, 1).unwrap();
        if kind == Kind::Switch {
            bits.write_bits(8, 1).unwrap(); // refresh mask
        }
        bits.write_bits(3, 0).unwrap(); // no explicit references
        bits.write_bits(7, 95).unwrap();
        bits.write_bits(7, 63).unwrap();
    }
    bits.write_bits(4, 0b1011).unwrap();
    obu(kind, bits)
}

#[test]
fn open_loop_keys_and_switches_do_not_become_closed_access_points() {
    let mut a = Av2TemporalAssembler::default();
    let unit = assemble(
        &mut a,
        vec![td(), seq(), open_or_switch(Kind::OpenLoopKey, 0)],
    )
    .unwrap();
    assert_eq!(unit.random_access(), Av2RandomAccess::OpenOrSwitch);
    assert_eq!(unit.frames()[0].output(), Av2Output::Implicit);
    assert_eq!(unit.frames()[0].info().ref_long_term_id, [3]);
    for kind in [Kind::RasFrame, Kind::Switch] {
        let mut records = vec![td()];
        if kind == Kind::RasFrame {
            records.push(seq());
        }
        records.push(open_or_switch(kind, 0));
        let unit = assemble(&mut a, records).unwrap();
        assert_eq!(unit.display_size(), Some((96, 64)));
        assert!(!unit.is_closed_random_access());
        assert_eq!(
            unit.frames()[0].info().restricted_prediction_switch,
            Some(true)
        );
        assert_eq!(
            unit.random_access(),
            if kind == Kind::RasFrame {
                Av2RandomAccess::OpenOrSwitch
            } else {
                Av2RandomAccess::NotSignalled
            }
        );
    }
}

fn reference_sized_frame(primary: Option<u8>) -> Av2Obu {
    let mut inter = MsbBitWriter::new();
    inter.write_bits(3, 0b111).unwrap();
    inter.write_bit(true); // inter
    inter.write_bit(true); // immediate
    inter.write_bit(true); // size override
    inter.write_bits(7, 3).unwrap();
    inter.write_bit(primary.is_some());
    inter.write_bit(false); // disable cross-frame CDF
    if let Some(index) = primary {
        inter.write_bits(3, index.into()).unwrap();
    }
    inter.write_bit(false); // short refresh absent
    inter.write_bit(true); // explicit reference list
    inter.write_bits(3, 1).unwrap(); // one reference
    inter.write_bits(3, 2).unwrap(); // slot 2
    inter.write_bit(true); // found_ref, inherit its size
    inter.write_bits(4, 0b1011).unwrap();
    obu(Kind::RegularTileGroup, inter)
}

#[test]
fn reference_derived_size_and_unresolved_grain_stay_unknown() {
    for primary in [None, Some(0)] {
        let frame = reference_sized_frame(primary);
        let sequence = seq();
        let ctx = Av2FrameContext {
            kind: frame.header().obu_type,
            sequence: &sequence,
            multi_frame: None,
        };
        let report = Av2FrameInfo::inspect_bytes_with(frame.payload().clone(), ctx);
        let tu = assemble(
            &mut Av2TemporalAssembler::default(),
            vec![td(), sequence, frame],
        )
        .unwrap();
        assert_eq!(&report.parsed.unwrap(), tu.frames()[0].info());
        let code = report.tree.find_by_path("primary_ref_frame");
        assert_eq!(code.is_some(), primary.is_some());
        if let Some(code) = code {
            assert_eq!(
                code.desc.key,
                "codec-av2/frame_parameters@1.primary_ref_frame"
            );
            assert_eq!(code.value, SyntaxValue::UInt(0)); // list entry 0 points at slot 2
            assert_eq!(code.value_info().unwrap().label, "Reference index");
        }
        let params = tu.frames()[0].info().parameters.as_ref().unwrap();
        assert_eq!(params.primary_ref_frame, primary);
        assert_eq!(params.ref_frame_idx.as_deref(), Some(&[2][..]));
        assert_eq!(params.found_ref, [true]);
        assert!(tu.display_size().is_none());
    }
    let with_grain = assemble(
        &mut Av2TemporalAssembler::default(),
        vec![td(), new_layout(0xa5), clk()],
    )
    .unwrap();
    assert_eq!(with_grain.random_access(), Av2RandomAccess::RequiresContext);
}

#[test]
fn a_key_prefix_without_the_mandatory_quantizer_cannot_signal_closed_access() {
    let mut a = Av2TemporalAssembler::default();
    let prefix = Av2Obu::try_new(
        Av2ObuHeader::new(Kind::ClosedLoopKey),
        Bytes::from_static(&[0xe6, 0x01]),
    )
    .unwrap();
    a.push(44, td()).unwrap();
    a.push(46, seq()).unwrap();
    a.push(68, prefix).unwrap();
    let err = a.push(298, td()).unwrap_err();
    assert_eq!(err.assembly_offset(), Some(68));
    assert!(matches!(err, Av2CodecError::FrameHeader { .. }));
    a.push(300, seq()).unwrap();
    a.push(322, clk()).unwrap();
    let good = a.finish().unwrap().unwrap();
    assert!(good.is_closed_random_access());
    assert!(good.frames()[0].info().intra.unwrap().base_q_idx.is_some());

    let mut b = Av2TemporalAssembler::default();
    let hidden = Av2Obu::try_new(
        Av2ObuHeader::new(Kind::RegularTileGroup),
        Bytes::from_static(&[0xe0, 0x12, 0xac, 0xaa, 0x80]),
    )
    .unwrap();
    let sef = group(Kind::RegularSef, 0xd6);
    let pair = assemble(&mut b, vec![td(), seq(), hidden, sef]).unwrap();
    assert_eq!(pair.frames()[0].output(), Av2Output::NotOutput);
    assert_eq!(pair.frames()[1].output(), Av2Output::ShowExisting);
}

#[test]
fn a_clk_cannot_silently_replace_a_conflicting_definition_in_its_own_unit() {
    let mut a = Av2TemporalAssembler::default();
    let conflict = assemble(&mut a, vec![td(), new_layout(0xa5), seq(), clk()]).unwrap_err();
    assert_eq!(conflict.assembly_offset(), Some(24));
    assert!(matches!(
        conflict,
        Av2CodecError::Assembly {
            problem: Problem::SequenceChange,
            ..
        }
    ));
    let key = picture(Kind::ClosedLoopKey, 1, Av2Output::Immediate, None);
    rejected(
        vec![td(), seq(), new_layout(0xa5), seq(), mfh(64, 48), key],
        Problem::SequenceChange,
    );
    let same = assemble(&mut a, vec![td(), seq(), seq(), clk()]).unwrap();
    assert!(same.is_closed_random_access());
}

#[test]
fn annex_b_length_encoding_does_not_change_decoder_configuration() {
    let mut raw = vec![0x95, 0];
    raw.extend_from_slice(&IVF[47..68]);
    let long = Av2Obu::decode_exact(raw.as_slice()).unwrap();
    let mut a = Av2TemporalAssembler::default();
    let canonical = assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    let extended = assemble(&mut a, vec![td(), seq(), long, clk()]).unwrap();
    let config = extended.config().unwrap();
    assert!(config.same_decoder_config(canonical.config().unwrap()));
    assert_eq!(config.sequence_offset(), 24);
    assert_eq!(config.sequence().length_field_len(), 2);
    assert_eq!(config.sequence().encode_to_vec().unwrap(), raw);
    let explicit_header = Av2ObuHeader::try_new(Kind::SequenceHeader, 0, Some((0, 0))).unwrap();
    let explicit = Av2Obu::try_new(explicit_header, seq().payload().clone()).unwrap();
    let other = assemble(&mut a, vec![td(), explicit, clk()]).unwrap();
    assert!(!config.same_decoder_config(other.config().unwrap()));
}

#[test]
fn an_aligned_key_header_requires_coded_tile_bits_before_the_stop() {
    let mut a = Av2TemporalAssembler::default();
    let header = Av2ObuHeader::new(Kind::ClosedLoopKey);
    for bytes in [
        &[0xe6, 0, 0x10, 0x88][..],   // quantizer, no complete filter parameters
        &[0xe6, 0, 0x10, 0x88, 0],    // no transform fields
        &[0xe6, 0, 0x10, 0x88, 0, 0], // aligned header without a tile
        &[0xe6, 0, 0x10, 0x88, 0, 0, 0], // no tile stop
        &[0xe6, 0, 0x10, 0x88, 0, 0, 0x80, 0], // stop and padding only
        &[0xe6, 0, 0x10, 0x88, 0, 1, 0xf0], // nonzero alignment bit
    ] {
        let key = Av2Obu::try_new(header, Bytes::copy_from_slice(bytes)).unwrap();
        let error = assemble(&mut a, vec![td(), seq(), key]).unwrap_err();
        assert_eq!(error.assembly_offset(), Some(24));
        assert!(matches!(error, Av2CodecError::FrameHeader { .. }));
    }
    for bits in [0xc8, 0xa8] {
        // segmentation or quantization matrix not resolved
        let partial = Av2Obu::try_new(
            header,
            Bytes::from(vec![0xe6, 0, 0x10, bits, 0xff, 0xff, 0xff]),
        )
        .unwrap();
        let unit = assemble(&mut a, vec![td(), seq(), partial]).unwrap();
        assert_eq!(unit.random_access(), Av2RandomAccess::RequiresContext);
        assert!(unit.frames()[0].info().tile_group_payload.is_none());
    }
    let gray = Av2ObuStream::decode_exact(&include_bytes!("data/gray.obu")[..]).unwrap();
    let unit = assemble(&mut a, gray.obus).unwrap();
    assert!(unit.is_closed_random_access());
    assert_eq!(unit.frames()[0].info().tile_group_payload, Some(6..11));
}

#[test]
fn a_metadata_cancellation_needs_complete_headers_and_the_correct_position() {
    for (kind, prefix, suffix) in [
        (Kind::MetadataShort, &[8, 1, 0x80][..], &[0x88, 1, 0x80][..]),
        (
            Kind::MetadataGroup,
            &[0, 0, 1, 1, 0x80],
            &[0x80, 0, 1, 1, 0x80],
        ),
    ] {
        let header = Av2ObuHeader::new(kind);
        for byte in [0x40, 0xc0] {
            assert!(Av2Obu::try_new(header, Bytes::from(vec![byte])).is_err());
        }
        let prefix = Av2Obu::try_new(header, Bytes::copy_from_slice(prefix)).unwrap();
        let suffix = Av2Obu::try_new(header, Bytes::copy_from_slice(suffix)).unwrap();
        let unit = assemble(
            &mut Av2TemporalAssembler::default(),
            vec![td(), seq(), prefix, clk(), suffix.clone()],
        )
        .unwrap();
        assert!(unit.is_closed_random_access());
        rejected(vec![td(), seq(), suffix, clk()], Problem::ObuOrder);
    }
    let content = Av2Obu::try_new(
        Av2ObuHeader::new(Kind::MetadataShort),
        Bytes::from_static(&[0, 3, 0x41, 0x80]),
    )
    .unwrap();
    let unit = assemble(
        &mut Av2TemporalAssembler::default(),
        vec![td(), seq(), content, clk()],
    )
    .unwrap();
    assert_eq!(unit.random_access(), Av2RandomAccess::RequiresContext);
}

#[test]
fn nested_metadata_counts_share_a_budget_across_all_retained_records() {
    // A maximum-size group of two-byte cancellations. Two additional short
    // units overflow the aggregate budget despite a small encoded length.
    let mut payload = vec![0, 0xfe, 0x7f];
    payload.extend_from_slice(&[1, 1].repeat(16_383));
    payload.push(0x80);
    let group = Av2Obu::try_new(Av2ObuHeader::new(Kind::MetadataGroup), payload.into()).unwrap();
    let short = Av2Obu::try_new(
        Av2ObuHeader::new(Kind::MetadataShort),
        Bytes::from_static(&[8, 1, 0x80]),
    )
    .unwrap();
    let mut stream = Av2ObuStream {
        obus: vec![group, short.clone()],
    };
    let mut bytes = stream.encode_to_vec().unwrap();
    assert_eq!(
        Av2ObuStream::decode_exact(bytes.as_slice()).unwrap(),
        stream
    );
    bytes.extend_from_slice(&short.encode_to_vec().unwrap());
    stream.obus.push(short);
    assert!(Av2ObuStream::decode_exact(bytes.as_slice()).is_err());
    assert!(matches!(
        stream.encode_to_vec(),
        Err(Av2CodecError::MetadataLimit { .. })
    ));
    let mut assembler = Av2TemporalAssembler::default();
    for external in [true, false] {
        let result = if external {
            assembler.assemble_external_unit(0, stream.obus.clone())
        } else {
            let mut raw = vec![td()];
            raw.extend(stream.obus.iter().cloned());
            assemble(&mut assembler, raw)
        };
        assert!(matches!(
            result,
            Err(Av2CodecError::Assembly {
                problem: Problem::UnitLimit,
                ..
            })
        ));
        assert!(assembler.finish().unwrap().is_none());
    }
    stream.obus.pop();
    for _ in 0..2 {
        let mut raw = vec![td(), seq()];
        raw.extend(stream.obus.iter().cloned());
        raw.push(clk());
        assert!(
            assemble(&mut assembler, raw)
                .unwrap()
                .is_closed_random_access()
        );
    }
}

#[test]
fn conflicting_external_sequences_cannot_be_selected_by_an_optional_copy() {
    let gray = Av2ObuStream::decode_exact(&include_bytes!("data/gray.obu")[..]).unwrap();
    let smaller = &gray.obus[1];
    assert_eq!(smaller.sequence_header().unwrap().max_frame_width(), 64);
    for definitions in [[seq(), smaller.clone()], [smaller.clone(), seq()]] {
        let mut a = Av2TemporalAssembler::default();
        a.install_external_parameters(9900, &definitions).unwrap();
        for sample in [
            vec![clk()],
            vec![seq(), clk()],
            vec![smaller.clone(), clk()],
        ] {
            let error = a.assemble_external_unit(12_000, sample).unwrap_err();
            assert_eq!(
                error.assembly_offset(),
                Some(9900 + definitions[0].encoded_len())
            );
            assert!(matches!(
                error,
                Av2CodecError::Assembly {
                    problem: Problem::SequenceChange,
                    ..
                }
            ));
        }
    }

    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(9900, &[seq(), with_sequence_id(1), seq()])
        .unwrap();
    let external = a.assemble_external_unit(12_000, vec![clk()]).unwrap();
    let copied = a
        .assemble_external_unit(13_000, vec![seq(), clk()])
        .unwrap();
    assert_eq!(external.display_size(), Some((128, 96)));
    assert_eq!(external.display_size(), copied.display_size());
    assert_eq!(
        external.config().unwrap().sequence_offset(),
        9900 + 22 + with_sequence_id(1).encoded_len()
    );
    assert_eq!(copied.config().unwrap().sequence_offset(), 13_000);
    assert!(
        external
            .config()
            .unwrap()
            .same_decoder_config(copied.config().unwrap())
    );
    assert!(external.is_closed_random_access() && copied.is_closed_random_access());

    // A conflict in an unselected ID or a different extended layer has no
    // effect on ID 0 of the base layer.
    a.install_external_parameters(
        9900,
        &[
            seq(),
            with_sequence_id(1),
            remap_sequence_id(smaller.clone(), 1),
            in_extended_layer(smaller.clone(), 1),
        ],
    )
    .unwrap();
    let unit = a.assemble_external_unit(12_000, vec![clk()]).unwrap();
    assert!(unit.is_closed_random_access());
    assert_eq!(unit.config().unwrap().sequence_offset(), 9900);
}

#[test]
fn unresolved_parameter_obus_cannot_certify_a_random_access_point() {
    for kind in [
        Kind::OperatingPointSet,
        Kind::BufferRemovalTiming,
        Kind::ContentInterpretation,
    ] {
        let opaque = Av2Obu::try_new(Av2ObuHeader::new(kind), Bytes::from_static(&[0x80])).unwrap();
        let mut records = vec![td(), seq(), clk()];
        records.insert(
            if kind == Kind::OperatingPointSet {
                1
            } else {
                2
            },
            opaque,
        );
        let unit = assemble(&mut Av2TemporalAssembler::default(), records).unwrap();
        assert_eq!(
            unit.random_access(),
            Av2RandomAccess::RequiresContext,
            "{kind:?}"
        );
    }
}

#[test]
fn open_and_ras_access_require_independently_available_parameter_headers() {
    for kind in [Kind::OpenLoopKey, Kind::RasFrame] {
        let direct = open_or_switch(kind, 0);
        let via_mfh = open_or_switch(kind, 1);
        let mut a = Av2TemporalAssembler::default();
        assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
        assert!(matches!(
            assemble(&mut a, vec![td(), direct.clone()]),
            Err(Av2CodecError::Assembly {
                problem: Problem::MissingSequence(0),
                ..
            })
        ));
        let inline = assemble(&mut a, vec![td(), seq(), direct.clone()]).unwrap();
        assert_eq!(inline.random_access(), Av2RandomAccess::OpenOrSwitch);
        assert!(matches!(
            assemble(&mut a, vec![td(), new_layout(0xa5), direct.clone()]),
            Err(Av2CodecError::Assembly {
                problem: Problem::SequenceChange,
                ..
            })
        ));

        a.install_external_parameters(500, &[seq()]).unwrap();
        assemble(&mut a, vec![td(), mfh(64, 48), clk()]).unwrap();
        assert!(matches!(
            assemble(&mut a, vec![td(), via_mfh.clone()]),
            Err(Av2CodecError::Assembly {
                problem: Problem::MissingMultiFrame(1),
                ..
            })
        ));
        let inline = assemble(&mut a, vec![td(), mfh(64, 48), via_mfh.clone()]).unwrap();
        assert_eq!(inline.config().unwrap().multi_frame_offset(), Some(2));
        assert_eq!(inline.config().unwrap().sequence_offset(), 500);

        a.install_external_parameters(500, &[seq(), mfh(64, 48)])
            .unwrap();
        let external = a
            .assemble_external_unit(900, vec![via_mfh.clone()])
            .unwrap();
        assert_eq!(external.config().unwrap().multi_frame_offset(), Some(522));
        let regular = picture(Kind::RegularTileGroup, 1, Av2Output::Immediate, None);
        a.assemble_external_unit(1000, vec![mfh(48, 32), regular])
            .unwrap();
        assert!(matches!(
            a.assemble_external_unit(1100, vec![via_mfh]),
            Err(Av2CodecError::Assembly {
                problem: Problem::MissingMultiFrame(1),
                ..
            })
        ));
    }
    let mut a = Av2TemporalAssembler::default();
    assemble(&mut a, vec![td(), seq(), mfh(64, 48), clk()]).unwrap();
    let switch = assemble(&mut a, vec![td(), open_or_switch(Kind::Switch, 1)]).unwrap();
    assert_eq!(switch.config().unwrap().multi_frame_offset(), Some(24));
    let hidden = picture(Kind::RegularTileGroup, 0, Av2Output::NotOutput, None);
    assert!(matches!(
        assemble(
            &mut a,
            vec![td(), hidden, open_or_switch(Kind::RasFrame, 0)]
        ),
        Err(Av2CodecError::Assembly {
            problem: Problem::MissingSequence(0),
            ..
        })
    ));
}

fn in_extended_layer(obu: Av2Obu, x: u8) -> Av2Obu {
    let header = Av2ObuHeader::try_new(obu.header().obu_type, 0, Some((0, x))).unwrap();
    Av2Obu::try_new(header, obu.payload().clone()).unwrap()
}

#[test]
fn random_access_is_independent_in_each_extended_layer() {
    let mut a = Av2TemporalAssembler::default();
    assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    let next = assemble(
        &mut a,
        vec![
            td(),
            regular(),
            in_extended_layer(seq(), 1),
            in_extended_layer(clk(), 1),
        ],
    )
    .unwrap();
    assert_eq!(next.frames()[0].config().sequence_offset(), 2);
    assert_eq!(next.frames()[1].header().xlayer_id(), 1);
    assert_eq!(next.random_access(), Av2RandomAccess::RequiresContext);
    assert!(assemble(&mut a, vec![td(), regular()]).is_ok());
}

#[test]
fn local_padding_needs_its_own_coded_extended_layer() {
    use codec_av2::obu::GLOBAL_XLAYER_ID;
    let padding = Av2Obu::try_new(Av2ObuHeader::new(Kind::Padding), Bytes::new()).unwrap();
    for pos in 1..=3 {
        for x in [0, 1, GLOBAL_XLAYER_ID] {
            let mut records = vec![td(), seq(), clk()];
            records.insert(pos, in_extended_layer(padding.clone(), x));
            let result = assemble(&mut Av2TemporalAssembler::default(), records);
            if x == 1 {
                let error = result.unwrap_err();
                assert_eq!(error.assembly_offset(), Some([2, 24, 242][pos - 1]));
                assert!(matches!(
                    error,
                    Av2CodecError::Assembly {
                        problem: Problem::LayerDependency,
                        ..
                    }
                ));
            } else {
                assert!(result.unwrap().is_closed_random_access());
            }
        }
    }
    let mut a = Av2TemporalAssembler::default();
    let unit = assemble(
        &mut a,
        vec![
            td(),
            seq(),
            clk(),
            in_extended_layer(padding, 1),
            in_extended_layer(seq(), 1),
            in_extended_layer(clk(), 1),
        ],
    )
    .unwrap();
    assert_eq!(unit.frames().len(), 2);
}

#[test]
fn external_global_metadata_cancellations_preserve_real_parameter_offsets() {
    let short = Av2Obu::decode_exact(&[5, 0xa0, 0x1f, 8, 1, 0x80][..]).unwrap();
    let group = Av2Obu::decode_exact(&[7, 0xa4, 0x1f, 0, 0, 1, 1, 0x80][..]).unwrap();
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(0, &[short.clone(), seq()])
        .unwrap();
    let unit = a.assemble_external_unit(200, vec![clk()]).unwrap();
    assert_eq!(unit.config().unwrap().sequence_offset(), 6);
    assert!(unit.is_closed_random_access());
    a.install_external_parameters(10, &[short.clone(), group, seq(), mfh(64, 48)])
        .unwrap();
    let key = picture(Kind::ClosedLoopKey, 1, Av2Output::Immediate, None);
    let unit = a.assemble_external_unit(200, vec![key]).unwrap();
    assert_eq!(unit.config().unwrap().sequence_offset(), 24);
    assert_eq!(unit.config().unwrap().multi_frame_offset(), Some(46));
    assert!(unit.is_closed_random_access());
    let suffix = Av2Obu::decode_exact(&[5, 0xa0, 0x1f, 0x88, 1, 0x80][..]).unwrap();
    let content = Av2Obu::decode_exact(&[6, 0xa0, 0x1f, 0, 3, 0x41, 0x80][..]).unwrap();
    for bad in [suffix, content, in_extended_layer(short.clone(), 0), clk()] {
        let kind = bad.header().obu_type;
        let err = a
            .install_external_parameters(100, &[short.clone(), bad, seq()])
            .unwrap_err();
        assert_eq!(err.assembly_offset(), Some(106));
        assert!(
            matches!(err, Av2CodecError::Assembly {problem: Problem::UnsupportedExternalParameter(k), ..} if k == kind)
        );
        assert!(a.assemble_external_unit(200, vec![clk()]).is_err());
    }
    assert!(a.install_external_parameters(0, &[seq(), short]).is_err());
}
