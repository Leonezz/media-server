use bytes::Bytes;
use codec_av2::{
    assembly::{
        Av2AssemblyError as Problem, Av2Output, Av2OutputOrder, Av2RandomAccess,
        Av2TemporalAssembler, Av2TemporalUnit,
    },
    errors::{Av2CodecError, Av2CodecResult},
    frame::{
        Av2ContinuationContext, Av2FrameContext, Av2FrameInfo, Av2ReferenceState, Av2TileGroup,
    },
    obu::{Av2Obu, Av2ObuHeader, Av2ObuStream, Av2ObuType as Kind},
};
use wire_codec::{
    BitHit, BitPos, BitRead, BitWrite, ByteReader, MsbBitReader, MsbBitWriter, NodeStatus,
    SyntaxValue, WireDecode, WireEncode, WireInspect, WireInspectWith,
};

#[path = "assembly/access.rs"]
mod access;
#[path = "assembly/output.rs"]
mod output;
#[path = "assembly/streams.rs"]
mod streams;
#[path = "assembly/tools.rs"]
mod tools;

// SVT-AV2 v0.1.0, two IVF records. Only their independently bounded Annex B
// payloads enter the codec. The container timestamps are deliberately unused.
const IVF: &[u8] = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");

fn assemble_fixture() -> Vec<Av2TemporalUnit> {
    assemble_records(IVF, &[(44, 286), (298, 551)])
}

fn assemble_records(bytes: &'static [u8], ranges: &[(usize, usize)]) -> Vec<Av2TemporalUnit> {
    let mut assembler = Av2TemporalAssembler::default();
    let mut units = Vec::new();
    for &(mut offset, end) in ranges {
        let input = Bytes::from_static(&bytes[offset..end]);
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

// Independent §5.18.2 headers for the SVT sequence, followed by a short tile.
// These vectors test syntax and delimitation without arithmetic decoding.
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
    bits.write_bit(false); // disable_cdf_update
    intra_tools(&mut bits);
    bits.byte_align_zero();
    bits.write_bits(4, 0b1011).unwrap();
    obu(kind, bits)
}

fn intra_tools(bits: &mut MsbBitWriter) {
    quantizer_to_tx_mode(bits);
    bits.write_bits(2, 0).unwrap(); // full transform set
}

fn quantizer_to_tx_mode(bits: &mut MsbBitWriter) {
    bits.write_bits(8, 124).unwrap(); // base quantizer
    bits.write_bits(3, 0).unwrap(); // no segmentation, QM or delta Q
    bits.write_bits(2, 0).unwrap(); // no Y filters, so no UV filter flags
    bits.write_bits(2, 0).unwrap(); // GDF and CDEF disabled
    bits.write_bits(4, 0).unwrap(); // RESTORE_NONE for Y, U and V
    bits.write_bit(false); // no CCSO
    bits.write_bit(false); // largest transform
}

fn inter_tools(bits: &mut MsbBitWriter, switch: bool) {
    bits.write_bits(2, 0).unwrap(); // screen content, intra block copy
    bits.write_bit(true); // quarter-pel precision
    bits.write_bit(true); // switchable interpolation
    bits.write_bit(false); // disable_cdf_update
    quantizer_to_tx_mode(bits);
    bits.write_bit(false); // reference_select
    if !switch {
        bits.write_bit(false);
    } // skip_mode_present
    bits.write_bit(false); // allow_warpmv_mode
    bits.write_bits(2, 0).unwrap(); // full transform set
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

fn one_output<T: Copy>(
    order: &mut Av2OutputOrder<T>,
    unit: &Av2TemporalUnit,
    producer: T,
) -> Option<codec_av2::assembly::Av2ImplicitOutputs<T>> {
    assert_eq!(unit.frames().len(), 1);
    let mut outputs = order.observe_unit(unit, |_| producer)?;
    assert_eq!(outputs.len(), 1);
    outputs.pop()
}

#[test]
fn svt_delayed_picture_needs_a_trigger_and_unbroken_history() {
    let units = assemble_fixture();
    let mut order = Av2OutputOrder::default();
    let empty = |out: codec_av2::assembly::Av2ImplicitOutputs<usize>| {
        assert!(out.before.is_empty() && out.after.is_empty());
    };
    empty(one_output(&mut order, &units[0], 0).unwrap());
    empty(one_output(&mut order, &units[1], 1).unwrap());
    let release = one_output(&mut order, &units[2], 2).unwrap();
    assert!(release.before.is_empty());
    assert_eq!(release.after, [1]);
    empty(one_output(&mut order, &units[0], 3).unwrap());
    empty(one_output(&mut order, &units[1], 4).unwrap());
    order.reset();
    assert!(one_output(&mut order, &units[2], 5).is_none());
    empty(one_output(&mut order, &units[0], 6).unwrap());
    empty(one_output(&mut order, &units[1], 7).unwrap());
    // Replaying a key from a different assembly cannot flush old pending output.
    empty(one_output(&mut order, &units[0], 8).unwrap());
    let mut assembler = Av2TemporalAssembler::default();
    let first = assemble(&mut assembler, vec![td(), seq(), clk()]).unwrap();
    let pending = assemble(&mut assembler, vec![td(), regular()]).unwrap();
    let next_key = assemble(&mut assembler, vec![td(), seq(), clk()]).unwrap();
    empty(one_output(&mut order, &first, 9).unwrap());
    empty(one_output(&mut order, &pending, 10).unwrap());
    let restart = one_output(&mut order, &next_key, 11).unwrap();
    assert_eq!(restart.before, [10]);
    assert!(restart.after.is_empty());
}

fn ordered_picture(
    assembler: &mut Av2TemporalAssembler,
    kind: Kind,
    output: Av2Output,
    hint: u8,
    slot: u8,
) -> Av2TemporalUnit {
    let body = picture_at(kind, 0, output, None, hint, slot);
    assemble(assembler, vec![td(), seq(), body]).unwrap()
}

#[test]
fn implicit_output_stops_at_holes_and_releases_each_slot_once() {
    use Av2Output::{Immediate, Implicit};
    use Kind::{ClosedLoopKey, RegularTileGroup};
    let mut order = Av2OutputOrder::default();
    let mut assembler = Av2TemporalAssembler::default();
    let mut step = |kind, output, hint, slot| {
        let unit = ordered_picture(&mut assembler, kind, output, hint, slot);
        one_output(&mut order, &unit, hint).unwrap()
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
    let mut assembler = Av2TemporalAssembler::default();
    let key = assemble(&mut assembler, vec![td(), seq(), clk()]).unwrap();
    one_output(&mut order, &key, 0).unwrap();
    let pending = ordered_picture(
        &mut assembler,
        Kind::RegularTileGroup,
        Av2Output::Implicit,
        2,
        2,
    );
    one_output(&mut order, &pending, 1).unwrap();
    let next = picture_at(Kind::RegularTileGroup, 1, Av2Output::Immediate, None, 1, 1);
    let changed = assemble(&mut assembler, vec![td(), seq(), mfh(64, 48), next]).unwrap();
    assert!(
        !units[0]
            .config()
            .unwrap()
            .same_decoder_config(changed.config().unwrap())
    );
    assert_eq!(one_output(&mut order, &changed, 2).unwrap().after, [1]);

    // Duplicate hints in the same output layer cannot prove two displays.
    let key = assemble(&mut assembler, vec![td(), seq(), clk()]).unwrap();
    one_output(&mut order, &key, 3).unwrap();
    let pending = ordered_picture(
        &mut assembler,
        Kind::RegularTileGroup,
        Av2Output::Implicit,
        2,
        2,
    );
    one_output(&mut order, &pending, 4).unwrap();
    let duplicate = picture_at(Kind::RegularTileGroup, 0, Av2Output::Implicit, None, 2, 5);
    assert!(matches!(
        assemble(&mut assembler, vec![td(), seq(), duplicate]),
        Err(Av2CodecError::Assembly {
            offset: 24,
            problem: Problem::OutputOrder { mlayer: 0, hint: 2 },
        })
    ));
    assert!(one_output(&mut order, &units[2], 6).is_none());
    one_output(&mut order, &units[0], 7).unwrap();
    one_output(&mut order, &units[1], 8).unwrap();
    one_output(&mut order, &units[2], 9).unwrap();
    assert!(one_output(&mut order, &units[2], 10).is_none());
}

#[test]
fn implicit_output_expands_wrapped_hints_and_flushes_before_overwrite() {
    use Av2Output::{Immediate, Implicit};
    use Kind::{ClosedLoopKey, RegularTileGroup};
    let mut order = Av2OutputOrder::default();
    let mut assembler = Av2TemporalAssembler::default();
    let mut step = |kind, output, hint, slot| {
        let unit = ordered_picture(&mut assembler, kind, output, hint, slot);
        one_output(&mut order, &unit, hint).unwrap()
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
    let next = picture_at(Kind::RegularTileGroup, 1, Av2Output::Immediate, None, 5, 2);
    let second = assemble(&mut a, vec![td(), next.clone()]).unwrap();
    assert!(cfg.same_decoder_config(second.config().unwrap()));
    assert_eq!(second.display_size(), Some((64, 48)));
    let resized = picture_at(Kind::RegularTileGroup, 1, Av2Output::Immediate, None, 6, 2);
    let third = assemble(&mut a, vec![td(), mfh(60, 40), resized]).unwrap();
    assert_eq!(third.display_size(), Some((60, 40)));
    assert!(!cfg.same_decoder_config(third.config().unwrap()));
    assert!(cfg.is_inband_mfh_update(third.config().unwrap()));
    let smaller = picture_at(
        Kind::RegularTileGroup,
        1,
        Av2Output::Immediate,
        Some((32, 24)),
        7,
        2,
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
    assert_eq!(tu.display_size(), Some((128, 96)));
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
    rejected(vec![td(), padded.clone()], Problem::ParameterLimit);
    rejected(vec![td(), seq(), padded, clk()], Problem::ParameterLimit);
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
        header: key.header(),
        references: None,
        first_picture_in_tu: true,
        sequence: &seq,
        multi_frame: None,
    };
    let payload = key.payload().clone();
    let report = Av2FrameInfo::inspect_bytes_with(payload.clone(), ctx);
    let parsed = report.parsed.unwrap();
    assert_eq!(&parsed, assemble_fixture()[0].frames()[0].info());
    assert_eq!(parsed.tile_groups[0].tiles[0].data, 6..payload.len());
    let mode = report
        .tree
        .find_by_path("frame_header_info.tools.tx_mode_select")
        .unwrap();
    assert_eq!(mode.value_info().unwrap().label, "TX_MODE_LARGEST");
    let set = report
        .tree
        .find_by_path("frame_header_info.tools.reduced_tx_set")
        .unwrap();
    assert_eq!(set.value_info().unwrap().label, "Full set");
    assert!(set.desc.semantics.values.unwrap().lookup(4).is_none());
    assert_eq!(
        parsed
            .tools
            .as_deref()
            .unwrap()
            .deblocking
            .unwrap()
            .apply_deblocking_filter,
        [false; 4]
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
            "frame_header_info.disable_cdf_update",
            17,
            18,
            SyntaxValue::Bool(false),
        ),
        (
            "frame_header_info.quantization.base_q_idx",
            18,
            26,
            SyntaxValue::UInt(66),
        ),
        (
            "frame_header_info.tools.segments.segmentation_enabled",
            26,
            27,
            SyntaxValue::Bool(false),
        ),
        (
            "frame_header_info.tools.segments.using_qmatrix",
            27,
            28,
            SyntaxValue::Bool(false),
        ),
        (
            "frame_header_info.tools.segments.delta_q_present",
            28,
            29,
            SyntaxValue::Bool(true),
        ),
        (
            "frame_header_info.tools.segments.delta_q_res",
            29,
            31,
            SyntaxValue::UInt(0),
        ),
        (
            "frame_header_info.tools.tx_mode_select",
            40,
            41,
            SyntaxValue::Bool(false),
        ),
        (
            "frame_header_info.tools.reduced_tx_set",
            41,
            43,
            SyntaxValue::UInt(0),
        ),
        (
            "frame_header_info.tile_groups[0].alignment[4].zero_bit",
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

fn explicit_inter_header(slot: u8, refresh: u8, primary: Option<u8>) -> MsbBitWriter {
    let mut bits = MsbBitWriter::new();
    bits.write_bits(3, 0b111).unwrap(); // first, MFH 0, sequence 0
    bits.write_bit(true); // inter
    bits.write_bit(true); // immediate
    bits.write_bit(true); // frame_size_override_flag
    bits.write_bits(7, 2).unwrap(); // after both the key and a possible RAS at 1
    bits.write_bit(primary.is_some());
    bits.write_bit(false); // cross-frame CDF allowed
    if let Some(index) = primary {
        bits.write_bits(3, index.into()).unwrap();
    }
    bits.write_bit(true);
    bits.write_bits(3, refresh.into()).unwrap();
    bits.write_bit(true); // explicit map
    bits.write_bits(3, 1).unwrap(); // one reference
    bits.write_bits(3, slot.into()).unwrap();
    bits.write_bit(true); // found_ref
    bits
}

fn finish_inter(mut bits: MsbBitWriter) -> Av2Obu {
    bits.write_bit(false); // temporal motion vectors
    inter_tools(&mut bits, false);
    bits.byte_align_zero();
    bits.write_bits(8, 0xb0).unwrap();
    obu(Kind::RegularTileGroup, bits)
}

#[test]
fn inherited_size_uses_only_live_slots_and_a_failure_forgets_the_map() {
    let sequence = seq();
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(46, std::slice::from_ref(&sequence))
        .unwrap();
    let key = picture_at(
        Kind::ClosedLoopKey,
        0,
        Av2Output::Immediate,
        Some((64, 48)),
        0,
        0,
    );
    let first = a.assemble_external_unit(100, vec![key.clone()]).unwrap();
    let mut state = Av2ReferenceState::default();
    state.observe(&first.frames()[0], true);
    let inter = finish_inter(explicit_inter_header(0, 2, Some(0)));
    let second = a.assemble_external_unit(130, vec![inter.clone()]).unwrap();
    assert_eq!(second.display_size(), Some((64, 48)));
    let info = second.frames()[0].info();
    assert!(info.has_all_tiles());
    assert_eq!(info.reference_slots(), Some(&[0][..]));
    assert_eq!(info.primary_reference(), Some(0));
    assert_eq!(info.refresh_mask(), Some(4));
    assert_eq!(info.parameters.as_ref().unwrap().found_ref, [true]);
    let ctx = Av2FrameContext {
        header: inter.header(),
        sequence: &sequence,
        multi_frame: None,
        references: Some(&state),
        first_picture_in_tu: true,
    };
    // The key writes all eight positions, but only the lowest is valid.
    let missing = finish_inter(explicit_inter_header(1, 2, None));
    let trace = Av2FrameInfo::inspect_bytes_with(missing.payload().clone(), ctx);
    assert!(trace.parsed.is_err());
    let index = trace
        .tree
        .find_by_path("frame_header_info.parameters.reference[0].ref_frame_idx")
        .unwrap();
    assert_eq!(index.status, NodeStatus::Invalid);
    assert_eq!(index.span.start, BitPos::from_total_bits(0, 23));
    let invalid = finish_inter(explicit_inter_header(0, 2, Some(1)));
    let trace = Av2FrameInfo::inspect_bytes_with(invalid.payload().clone(), ctx);
    assert!(trace.parsed.is_err());
    assert_eq!(
        trace
            .tree
            .find_by_path("frame_header_info.parameters.primary_ref_frame")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
    let error = a.assemble_external_unit(160, vec![missing]).unwrap_err();
    assert_eq!(error.assembly_offset(), Some(160));
    let joined = a.assemble_external_unit(190, vec![inter.clone()]).unwrap();
    assert_eq!(joined.display_size(), None);
    assert!(joined.frames()[0].info().missing_reference_history());
    assert!(!joined.frames()[0].info().has_all_tiles());
    a.assemble_external_unit(220, vec![key]).unwrap();
    assert_eq!(
        a.assemble_external_unit(250, vec![inter])
            .unwrap()
            .display_size(),
        Some((64, 48))
    );
}

fn enable_inter_flag(field: &str) -> Av2Obu {
    set_inter_flag(field, true)
}

fn set_inter_flag(field: &str, enabled: bool) -> Av2Obu {
    let sequence = seq();
    let mut encoded = sequence.encode_to_vec().unwrap();
    let trace = Av2Obu::inspect_slice(&encoded);
    let node = trace.tree.nodes.iter().find(|n| n.name() == field).unwrap();
    assert_eq!(node.value, SyntaxValue::Bool(!enabled));
    let bit = node.span.start.to_wire_bits() as usize;
    encoded[bit / 8] ^= 1 << (7 - bit % 8);
    Av2Obu::decode_exact(&encoded[..]).unwrap()
}

#[test]
fn inactive_bru_requires_the_target_slot_and_trailing_bits() {
    let sequence = enable_inter_flag("enable_bru");
    let mut a = Av2TemporalAssembler::default();
    let make = |refresh, stop| {
        let mut bits = explicit_inter_header(0, refresh, None);
        bits.write_bit(true); // use_bru, bru_ref inferred zero
        bits.write_bit(true); // bru_inactive
        bits.write_bit(stop);
        bits.write_bit(!stop);
        obu(Kind::RegularTileGroup, bits)
    };
    assemble(&mut a, vec![td(), sequence.clone(), clk()]).unwrap();
    let inactive = assemble(&mut a, vec![td(), make(0, true)]).unwrap();
    let info = inactive.frames()[0].info();
    let prediction = info.prediction.unwrap();
    assert_eq!(prediction.bru_ref, Some(0));
    assert!(prediction.bru_inactive);
    assert_eq!(info.base_q_idx(), Some(66));
    assert!(info.header_bits().is_some() && info.tile_groups.is_empty());
    for malformed in [make(1, true), make(0, false)] {
        assemble(&mut a, vec![td(), sequence.clone(), clk()]).unwrap();
        assert!(assemble(&mut a, vec![td(), malformed]).is_err());
    }
}

#[test]
fn tip_output_selects_past_and_future_and_uses_no_tile_payload() {
    let mut a = Av2TemporalAssembler::default();
    assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    assemble(&mut a, vec![td(), regular()]).unwrap();
    let mut bits = MsbBitWriter::new();
    bits.write_bits(2, 0b11).unwrap(); // MFH 0, sequence 0
    bits.write_bit(true); // immediate
    bits.write_bit(false); // default dimensions
    bits.write_bits(7, 1).unwrap(); // between the two references
    bits.write_bit(false); // implicit primary
    bits.write_bit(true);
    bits.write_bits(3, 4).unwrap();
    bits.write_bit(false); // implicit map
    bits.write_bit(true); // use_ref_frame_mvs
    bits.write_bit(true); // hole fill, equal weights inferred
    bits.write_bit(false); // vector is present
    bits.write_bits(4, 3).unwrap();
    bits.write_bits(4, 0).unwrap();
    bits.write_bit(true); // negative row only
    bits.write_bit(false); // no sharp filtering
    bits.write_bit(true); // regular filter
    bits.write_bit(true); // trailing one
    let tip = obu(Kind::RegularTip, bits);
    let unit = assemble(&mut a, vec![td(), tip.clone()]).unwrap();
    let info = unit.frames()[0].info();
    assert_eq!(info.reference_slots(), Some(&[0, 1][..]));
    assert_eq!(info.base_q_idx(), Some(93));
    assert_eq!(info.primary_reference(), Some(1));
    let p = info.prediction.unwrap();
    assert_eq!(p.tip_global_wtd_index, None);
    let mv = p.tip_motion.unwrap();
    assert_eq!((mv.tip_mv_row, mv.tip_mv_row_sign), (Some(3), Some(true)));
    assert_eq!((mv.tip_mv_col, mv.tip_mv_col_sign), (Some(0), None));
    assert_eq!(mv.tip_regular, Some(true));
    assert!(info.tile_groups.is_empty() && info.disable_cdf_update.is_none());
    assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    assert!(assemble(&mut a, vec![td(), tip]).is_err());
}

#[test]
fn bridge_crops_the_source_and_show_existing_observes_the_completed_replacement() {
    let mut a = Av2TemporalAssembler::default();
    assemble(&mut a, vec![td(), seq(), clk()]).unwrap();
    let mut bits = MsbBitWriter::new();
    bits.write_bit(true); // direct sequence, no MFH
    bits.write_bits(3, 0).unwrap(); // slot zero
    bits.write_bit(false); // implicit overwrite
    bits.write_bits(7, 63).unwrap();
    bits.write_bits(7, 47).unwrap();
    bits.write_bit(true); // trailing one
    let bridge = obu(Kind::BridgeFrame, bits);
    // The bridge inherits hint 0 from the already displayed key. An explicit
    // hint 1 can display the replacement without repeating that output hint.
    let unit = assemble(&mut a, vec![td(), bridge, access::show_slot(0, 1)]).unwrap();
    let info = unit.frames()[0].info();
    assert_eq!(info.refresh_mask(), Some(1));
    assert_eq!(info.base_q_idx(), Some(66));
    assert_eq!(info.display_order_hint(), Some(0));
    assert!(info.tile_info.is_some() && info.tile_groups.is_empty());
    assert_eq!(unit.display_size(), Some((64, 48)));
    let sef = group(Kind::RegularSef, 0xc6); // cannot derive after being shown
    assert!(assemble(&mut a, vec![td(), sef]).is_err());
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

// Closed key with an inherited uniform grid. A copy repeats precisely the
// frame_header bits, never the first group's range or its alignment.
fn tiled_key(count: u16, start: u16, end: u16, copy_hint: Option<u8>) -> Av2Obu {
    let mut bits = MsbBitWriter::new();
    let n = count.ilog2();
    bits.write_bit(start == 0);
    if start != 0 {
        bits.write_bit(copy_hint.is_some());
    }
    if start == 0 || copy_hint.is_some() {
        bits.write_uvlc(0).unwrap(); // MFH
        bits.write_uvlc(0).unwrap(); // sequence
        bits.write_bits(3, 1).unwrap(); // long-term ID + 1
        bits.write_bit(true); // immediate
        bits.write_bit(false); // size override
        bits.write_bits(7, u64::from(copy_hint.unwrap_or(0)))
            .unwrap();
        bits.write_bits(3, 0).unwrap(); // screen, intraBC, CDF
        bits.write_bits(n, 0).unwrap(); // context update tile
        bits.write_bits(2, 0).unwrap(); // one-byte lengths
        intra_tools(&mut bits);
    }
    bits.write_bit(true);
    bits.write_bits(n, u64::from(start)).unwrap();
    bits.write_bits(n, u64::from(end)).unwrap();
    bits.byte_align_zero();
    for tile in start..=end {
        if tile < end {
            bits.write_bits(8, 0).unwrap();
        }
        bits.write_bits(8, 0xb0).unwrap();
    }
    obu(Kind::ClosedLoopKey, bits)
}

#[test]
fn all_tile_length_widths_are_little_endian_and_cannot_borrow_the_next_payload() {
    let sequence = new_layout(0xb1);
    let head = tiled_key(2, 0, 1, None);
    let ctx = Av2FrameContext {
        header: head.header(),
        sequence: &sequence,
        multi_frame: None,
        references: None,
        first_picture_in_tu: true,
    };
    assert_eq!(head.payload().len(), 9);
    for width in 1..=4usize {
        let mut raw = head.payload()[..6].to_vec();
        // 19..21 is tile_size_bytes_minus_1. Omit tg_start and tg_end
        // to select the whole grid, then finish the byte with zeros.
        raw[2] |= ((width - 1) as u8) << 3;
        raw[5] &= 0xf0;
        let size = if width == 1 { 3u32 } else { 259 };
        raw.extend_from_slice(&(size - 1).to_le_bytes()[..width]);
        let start = raw.len();
        raw.resize(start + size as usize, 0);
        raw[start] = 0xb0;
        let end = raw.len();
        raw.push(0x40);
        let bytes = Bytes::from(raw.clone());
        let report = Av2FrameInfo::inspect_bytes_with(bytes.clone(), ctx);
        let info = report.parsed.unwrap();
        assert!(info.has_all_tiles());
        let group = &info.tile_groups[0];
        assert!(!group.tile_start_and_end_present_flag);
        assert_eq!((group.tg_start, group.tg_end), (0, 1));
        assert_eq!(group.tiles[0].data, start..end);
        assert_eq!(group.tiles[1].data, end..end + 1);
        let length = report
            .tree
            .find_by_path("tiles[0].tile_size_minus_1")
            .unwrap();
        assert_eq!(length.value, SyntaxValue::UInt(u64::from(size - 1)));
        assert_eq!(length.span.start, BitPos::from_byte(6));
        assert_eq!(length.span.end, BitPos::from_byte(start));
        for split in 0..=bytes.len() {
            let mut buf = std::collections::VecDeque::with_capacity(bytes.len());
            buf.resize(bytes.len() - split, 0);
            buf.extend(&bytes[..split]);
            buf.drain(..bytes.len() - split);
            buf.extend(&bytes[split..]);
            let mut fragmented = ByteReader::new(buf);
            let value = Av2FrameInfo::decode_wire_with(&mut fragmented, ctx).unwrap();
            assert_eq!(value, info);
            assert_eq!(fragmented.remaining(), 0);
        }
        // Short width, missing data, absent last tile, and an impossible
        // size. The next OBU's length byte is never part of this reader.
        raw[6..start].fill(0xff);
        for bad in [
            bytes.slice(..start - 1),
            bytes.slice(..end - 1),
            bytes.slice(..end),
            Bytes::from(raw),
        ] {
            let mut plain = ByteReader::new(bad.clone());
            let result = Av2FrameInfo::decode_wire_with(&mut plain, ctx).unwrap_err();
            let (trace, rest) = Av2FrameInfo::inspect_prefix_with(bad, ctx);
            assert_eq!(plain.remaining(), rest.len());
            assert_eq!(result.to_string(), trace.parsed.unwrap_err().to_string());
        }
    }
}

#[test]
fn copied_header_excludes_group_range_and_checks_its_last_bit() {
    let sequence = new_layout(0xb1);
    let first = tiled_key(2, 0, 0, None);
    let copy = tiled_key(2, 1, 1, Some(0));
    let ctx = Av2FrameContext {
        header: first.header(),
        sequence: &sequence,
        multi_frame: None,
        references: None,
        first_picture_in_tu: true,
    };
    let info = Av2FrameInfo::inspect_bytes_with(first.payload().clone(), ctx)
        .parsed
        .unwrap();
    assert!(!info.has_all_tiles());
    let ctx = Av2ContinuationContext {
        first: &first,
        info: &info,
        group_index: 1,
        offset: 983,
    };
    let mut raw = copy.payload().to_vec();
    let last = 1 + info.header_bits().unwrap() as usize;
    raw[last / 8] ^= 1 << (7 - last % 8);
    let report = Av2TileGroup::inspect_bytes_with(raw.into(), ctx);
    assert!(matches!(
        report.parsed,
        Err(Av2CodecError::Assembly {
            offset: 983,
            problem: Problem::HeaderCopyMismatch
        })
    ));
    let bad = report
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "header_bit" && n.status == NodeStatus::Invalid)
        .unwrap();
    assert_eq!(bad.span.start, BitPos::from_total_bits(0, last));
    assert_eq!(bad.span.end, BitPos::from_total_bits(0, last + 1));
}

#[test]
fn global_motion_reads_rotation_and_translation_symbols_in_wire_order() {
    let mut a = Av2TemporalAssembler::default();
    let sequence = enable_inter_flag("enable_global_motion");
    assemble(&mut a, vec![td(), sequence, clk()]).unwrap();
    let mut bits = explicit_inter_header(0, 1, None);
    bits.write_bit(false); // ref-frame MVs
    inter_tools(&mut bits, false);
    bits.write_bit(true); // use_global_motion
    bits.write_bit(true); // our_ref == NumTotalRefs, default model
    bits.write_bit(true); // is_global
    bits.write_bit(true); // rotation and zoom
    for symbol in [1, 2, 3, 4] {
        bits.write_bit(false); // first subexponential bucket
        bits.write_bits(3, symbol).unwrap();
    }
    bits.byte_align_zero();
    bits.write_bits(8, 0xb0).unwrap();
    let unit = assemble(&mut a, vec![td(), obu(Kind::RegularTileGroup, bits)]).unwrap();
    let motion = unit.frames()[0].info().global_motion.as_ref().unwrap();
    assert_eq!(motion.our_ref, 1);
    assert_eq!(motion.their_ref, None);
    let model = motion.models[0].unwrap();
    assert!(model.is_rot_zoom);
    assert_eq!(
        model.parameters.map(|v| v.map(|v| v.symbol)),
        [Some(3), Some(4), Some(1), Some(2), None, None]
    );
}

#[test]
fn continuation_groups_belong_to_the_same_picture_and_keep_source_positions() {
    let mut a = Av2TemporalAssembler::default();
    let padding = Av2Obu::try_new(Av2ObuHeader::new(Kind::Padding), Bytes::new()).unwrap();
    let head = tiled_key(2, 0, 0, None);
    let tail = tiled_key(2, 1, 1, None);
    let two_columns = new_layout(0xb1);
    let unit = assemble(
        &mut a,
        vec![
            td(),
            two_columns.clone(),
            head.clone(),
            padding,
            tail.clone(),
        ],
    )
    .unwrap();
    assert_eq!(unit.frames().len(), 1);
    assert_eq!(unit.random_access(), Av2RandomAccess::Closed);
    let frame = &unit.frames()[0];
    assert_eq!(frame.obu_range(), 2..5);
    let grid = frame.tile_grid().unwrap();
    assert_eq!((grid.columns(), grid.rows()), (2, 1));
    let [(index, Some(extent))] = frame.continuations() else {
        panic!("missing tile range")
    };
    assert_eq!((*index, extent.tg_start, extent.tg_end), (4, 1, 1));
    let ctx = Av2ContinuationContext {
        first: &unit.obus()[2].obu,
        info: frame.info(),
        group_index: 1,
        offset: unit.obus()[4].offset,
    };
    let report = Av2TileGroup::inspect_bytes_with(tail.payload().clone(), ctx);
    assert_eq!(&report.parsed.unwrap(), &frame.info().tile_groups[1]);
    assert_eq!(frame.info().tile_groups[1].tiles[0].data, 1..2);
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
            head.clone(),
            group(Kind::RegularTileGroup, 0x39),
        ],
        Problem::OrphanContinuation,
    );
    rejected(
        vec![
            td(),
            two_columns.clone(),
            head.clone(),
            tail.clone(),
            tail.clone(),
        ],
        Problem::TileRange,
    );
    let layer = Av2ObuHeader::try_new(Kind::ClosedLoopKey, 0, Some((1, 0))).unwrap();
    let wrong = Av2Obu::try_new(layer, tail.payload().clone()).unwrap();
    // M1 is outside the activated sequence. An orphan in a legal layer
    // still fails the continuation checks above.
    rejected(
        vec![td(), two_columns, head, wrong],
        Problem::LayerDependency,
    );
    for (byte, field) in [
        (0x10, "tile_start_and_end_present_flag"),
        (0x29, "tg_start"),
        (0x31, "tg_end"),
    ] {
        let bytes = Bytes::from(vec![byte]);
        let mut plain = ByteReader::new(bytes.clone());
        let report = Av2TileGroup::inspect_bytes_with(bytes, ctx);
        assert_eq!(
            Av2TileGroup::decode_wire_with(&mut plain, ctx)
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
    let head = tiled_key(4, 0, 0, None);
    let first = tiled_key(4, 1, 1, None);
    let last = tiled_key(4, 2, 3, None);
    let gap = tiled_key(4, 3, 3, None);
    let seq = new_layout(0xb9);
    let mut a = Av2TemporalAssembler::default();
    let unit = assemble(
        &mut a,
        vec![td(), seq.clone(), head.clone(), first.clone(), last],
    )
    .unwrap();
    assert_eq!(unit.frames()[0].continuations().len(), 2);
    assert!(unit.is_closed_random_access());
    let tiles = &unit.frames()[0].info().tile_groups[2].tiles;
    assert_eq!(tiles[0].data, 2..3);
    assert_eq!(tiles[1].data, 3..4);
    let ctx = Av2ContinuationContext {
        first: &head,
        info: unit.frames()[0].info(),
        group_index: 2,
        offset: 179,
    };
    let trace = Av2TileGroup::inspect_bytes_with(gap.payload().clone(), ctx);
    assert!(matches!(
        trace.parsed,
        Err(Av2CodecError::Assembly {
            offset: 179,
            problem: Problem::TileRange
        })
    ));
    let field = trace.tree.find_by_path("tile_group_obu.tg_start").unwrap();
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(field.span.start, BitPos::from_total_bits(0, 3));
    assert_eq!(field.span.end, BitPos::from_total_bits(0, 5));
    rejected(
        vec![td(), seq.clone(), head.clone(), first.clone()],
        Problem::TileRange,
    );
    rejected(vec![td(), seq, head, first, gap], Problem::TileRange);
}

#[test]
fn copied_header_is_compared_through_the_last_resolved_field() {
    let seq = new_layout(0xb1);
    let head = tiled_key(2, 0, 0, None);
    let unit = assemble(
        &mut Av2TemporalAssembler::default(),
        vec![td(), seq.clone(), head.clone(), tiled_key(2, 1, 1, Some(0))],
    )
    .unwrap();
    assert_eq!(unit.frames().len(), 1);
    let [(3, Some(suffix))] = unit.frames()[0].continuations() else {
        panic!("missing copy range")
    };
    assert_eq!(suffix.prefix.frame_header_present_flag, Some(true));
    assert_eq!((suffix.tg_start, suffix.tg_end), (1, 1));
    assert!(unit.is_closed_random_access());
    rejected(
        vec![td(), seq, head, tiled_key(2, 1, 1, Some(1))],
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
    let switched = assemble(
        &mut a,
        vec![td(), new_layout(0xb1), tiled_key(2, 0, 1, None)],
    )
    .unwrap();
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
fn identical_parameter_bytes_and_offsets_preserve_the_selected_source() {
    let mut inputs = Av2TemporalAssembler::default();
    inputs.install_external_parameters(46, &[seq()]).unwrap();
    let mut candidate = inputs.clone();
    let inline = candidate
        .assemble_external_unit(46, vec![seq(), clk()])
        .unwrap();
    let external = inputs.assemble_external_unit(68, vec![clk()]).unwrap();
    let inline_config = inline.config().unwrap();
    let external_config = external.config().unwrap();
    assert_eq!(
        inline_config.sequence_offset(),
        external_config.sequence_offset()
    );
    assert!(inline_config.same_decoder_config(external_config));
    assert!(!inline_config.sequence_is_external());
    assert!(external_config.sequence_is_external());
    assert!(
        !candidate
            .assemble_external_unit(300, vec![regular()])
            .unwrap()
            .config()
            .unwrap()
            .sequence_is_external()
    );
    assert!(
        candidate
            .assemble_external_unit(700, vec![clk()])
            .unwrap()
            .config()
            .unwrap()
            .sequence_is_external()
    );
}

#[test]
fn inferred_layer_copy_keeps_only_the_matching_external_sequence() {
    let mut a = Av2TemporalAssembler::default();
    let external = in_extended_layer(seq(), 0);
    a.install_external_parameters(9000, std::slice::from_ref(&external))
        .unwrap();
    let first = a.assemble_external_unit(100, vec![seq(), clk()]).unwrap();
    for access in [access::open_key_at(8), open_or_switch(Kind::RasFrame, 0)] {
        let next = a
            .clone()
            .assemble_external_unit(500, vec![access.clone()])
            .unwrap();
        let restored = next.config().unwrap();
        assert_eq!(restored.sequence_offset(), 9000);
        assert_eq!(restored.sequence(), &external);
        assert!(!first.config().unwrap().same_decoder_config(restored));
        assert!(matches!(
            a.clone()
                .assemble_external_unit(500, vec![in_extended_layer(access.clone(), 1)]),
            Err(Av2CodecError::Assembly {
                problem: Problem::MissingSequence(0),
                ..
            })
        ));
        assert!(matches!(
            a.clone()
                .assemble_external_unit(500, vec![new_layout(0xb1), access]),
            Err(Av2CodecError::Assembly {
                offset: 500,
                problem: Problem::SequenceChange
            })
        ));
    }
}

#[test]
fn repeated_sequence_padding_preserves_sources_and_external_dependencies() {
    let pad = |obu: &Av2Obu| {
        let mut payload = obu.payload().to_vec();
        payload.extend([0, 0]);
        Av2Obu::try_new(obu.header(), payload.into()).unwrap()
    };
    let mfh = mfh(64, 48);
    let inactive = with_sequence_id(1);
    let key = picture(Kind::ClosedLoopKey, 1, Av2Output::Immediate, None);
    for (external, inline) in [(seq(), pad(&seq())), (pad(&seq()), seq())] {
        let mut a = Av2TemporalAssembler::default();
        a.install_external_parameters(9000, &[external.clone(), mfh.clone(), inactive.clone()])
            .unwrap();
        let first = a.assemble_external_unit(100, vec![key.clone()]).unwrap();
        let next = picture_at(Kind::RegularTileGroup, 1, Av2Output::Immediate, None, 5, 2);
        let repeated = a
            .assemble_external_unit(500, vec![inline.clone(), next])
            .unwrap();
        let selected = repeated.config().unwrap();
        assert!(first.config().unwrap().same_decoder_config(selected));
        assert!(!selected.sequence_is_external());
        assert_eq!(selected.sequence_offset(), 500);
        assert_eq!(selected.sequence(), &inline);
        assert_eq!(repeated.obus()[0].range(), 500..500 + inline.encoded_len());
        let mfh_offset = 9000 + external.encoded_len();
        assert_eq!(selected.multi_frame_offset(), Some(mfh_offset));
        assert!(selected.multi_frame_is_external());
        assert!(selected.external_parameters().eq([
            (9000, &external),
            (mfh_offset + mfh.encoded_len(), &inactive)
        ]));

        for frame in [
            key.clone(),
            access::open_key_at(8),
            open_or_switch(Kind::RasFrame, 1),
        ] {
            let restart = a.clone().assemble_external_unit(900, vec![frame]).unwrap();
            let restored = restart.config().unwrap();
            assert!(restored.sequence_is_external());
            assert_eq!(restored.sequence_offset(), 9000);
            assert_eq!(restored.sequence(), &external);
        }

        // A separate replay snapshot has different offsets and SH padding.
        // Equality must still compare the other declarations byte for byte.
        for (multi, other, coding, extras) in [
            (mfh.clone(), inactive.clone(), true, true),
            (pad(&mfh), inactive.clone(), false, true),
            (mfh.clone(), pad(&inactive), true, false),
        ] {
            a.install_external_parameters(2000, &[inline.clone(), multi, other])
                .unwrap();
            let replay = a.assemble_external_unit(100, vec![key.clone()]).unwrap();
            let replay = replay.config().unwrap();
            assert_eq!(selected.same_external_parameters(replay), extras);
            assert_eq!(selected.same_coding_parameters(replay), coding);
            assert_eq!(selected.same_decoder_config(replay), coding && extras);
        }
    }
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
    let next = picture_at(Kind::RegularTileGroup, 1, Av2Output::Immediate, None, 5, 2);
    let replaced = a
        .assemble_external_unit(904, vec![mfh(32, 16), next.clone()])
        .unwrap();
    assert_eq!(replaced.display_size(), Some((32, 16)));
    assert_eq!(replaced.config().unwrap().multi_frame_offset(), Some(904));
    let (external, inline) = (first.config().unwrap(), replaced.config().unwrap());
    assert!(!external.is_inband_mfh_update(inline));
    assert!(!inline.is_inband_mfh_update(external));
    assert!(
        a.assemble_external_unit(1004, vec![next.clone(), next.clone()])
            .is_err()
    );
    // A successfully replaced external MFH is unavailable even after
    // recovering from a broken TU. Reinstalling the declaration is explicit.
    assert!(matches!(
        a.assemble_external_unit(1104, vec![key.clone()]),
        Err(Av2CodecError::Assembly {
            problem: Problem::MissingMultiFrame(1),
            ..
        })
    ));
    a.install_external_parameters(400, &[seq(), mfh(64, 48)])
        .unwrap();
    let recovered = a.assemble_external_unit(1204, vec![key.clone()]).unwrap();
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
fn leading_only_headers_are_unavailable_to_regular_frames_after_open_access() {
    let mfh = Av2Obu::decode_exact(&[2, 0x0c, 0xc2][..]).unwrap();
    let mut base = Av2TemporalAssembler::default();
    base.assemble_external_unit(20, vec![seq(), clk()]).unwrap();
    base.assemble_external_unit(300, vec![seq(), access::open_key_at(4)])
        .unwrap();
    let leading = picture_at(Kind::LeadingTileGroup, 1, Av2Output::Immediate, None, 2, 2);
    let unit = base
        .assemble_external_unit(400, vec![seq(), mfh.clone(), leading])
        .unwrap();
    assert_eq!(unit.config().unwrap().multi_frame_offset(), Some(422));
    assert!(base.parameter_offsets().any(|o| o == 300));
    let regular = picture_at(Kind::RegularTileGroup, 1, Av2Output::Immediate, None, 5, 3);
    assert!(matches!(
        base.clone()
            .assemble_external_unit(500, vec![regular.clone()]),
        Err(Av2CodecError::Assembly {
            offset: 500,
            problem: Problem::MissingMultiFrame(1),
            ..
        })
    ));
    let next = base
        .assemble_external_unit(500, vec![mfh, regular])
        .unwrap();
    assert_eq!(next.config().unwrap().multi_frame_offset(), Some(500));
    assert_eq!(next.config().unwrap().sequence_offset(), 300);
    assert!(!base.parameter_offsets().any(|o| matches!(o, 400 | 422)));
}

#[test]
fn an_identical_leading_mfh_cannot_supply_the_next_regular_picture() {
    let mfh = Av2Obu::decode_exact(&[2, 0x0c, 0xc2][..]).unwrap();
    for external in [false, true] {
        let mut a = Av2TemporalAssembler::default();
        if external {
            a.install_external_parameters(1000, &[seq(), mfh.clone()])
                .unwrap();
        }
        a.assemble_external_unit(20, vec![seq(), clk()]).unwrap();
        a.assemble_external_unit(300, vec![seq(), mfh.clone(), access::open_key_at(4)])
            .unwrap();
        let leading = picture_at(Kind::LeadingTileGroup, 1, Av2Output::Immediate, None, 2, 2);
        let unit = a
            .assemble_external_unit(400, vec![mfh.clone(), leading])
            .unwrap();
        assert_eq!(unit.config().unwrap().multi_frame_offset(), Some(400));

        let regular = picture_at(Kind::RegularTileGroup, 1, Av2Output::Immediate, None, 5, 3);
        let result = a.clone().assemble_external_unit(500, vec![regular.clone()]);
        if external {
            let unit = result.unwrap();
            let config = unit.config().unwrap();
            assert!(config.multi_frame_is_external());
            assert_eq!(
                config.multi_frame_offset(),
                Some(1000 + seq().encoded_len())
            );
        } else {
            assert!(matches!(
                result,
                Err(Av2CodecError::Assembly {
                    offset: 500,
                    problem: Problem::MissingMultiFrame(1),
                })
            ));
        }
        let refreshed = a
            .assemble_external_unit(500, vec![mfh.clone(), regular])
            .unwrap();
        assert_eq!(refreshed.config().unwrap().multi_frame_offset(), Some(500));
        assert!(!a.parameter_offsets().any(|v| v == 322 || v == 400));
    }
}

#[test]
fn external_mfh_retirement_is_transactional_and_survives_new_closed_keys() {
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(400, &[seq(), mfh(64, 48)])
        .unwrap();
    let key = picture(Kind::ClosedLoopKey, 1, Av2Output::Immediate, None);
    a.assemble_external_unit(800, vec![key.clone()]).unwrap();
    let next = picture_at(Kind::RegularTileGroup, 1, Av2Output::Immediate, None, 5, 2);
    assert!(
        a.assemble_external_unit(900, vec![mfh(32, 16), next.clone(), next.clone()])
            .is_err()
    );
    let old = a.assemble_external_unit(1000, vec![key.clone()]).unwrap();
    assert_eq!(old.config().unwrap().multi_frame_offset(), Some(422));
    a.assemble_external_unit(1200, vec![mfh(64, 48), next.clone()])
        .unwrap();
    let repeated = a.assemble_external_unit(1300, vec![key.clone()]).unwrap();
    assert_eq!(repeated.config().unwrap().multi_frame_offset(), Some(422));
    a.assemble_external_unit(1500, vec![mfh(32, 16), next])
        .unwrap();
    assert!(!a.parameter_offsets().any(|o| o == 422));
    assert!(matches!(
        a.assemble_external_unit(1600, vec![key]),
        Err(Av2CodecError::Assembly {
            problem: Problem::MissingMultiFrame(1),
            ..
        })
    ));
    assert_eq!(old.display_size(), Some((64, 48)));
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
        bits.write_bit(false); // disable_cdf_update
        intra_tools(&mut bits);
        bits.byte_align_zero();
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
        inter_tools(&mut bits, true);
        bits.byte_align_zero();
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
fn reference_derived_size_stays_unknown_without_its_slot() {
    for primary in [None, Some(0)] {
        let frame = reference_sized_frame(primary);
        let sequence = seq();
        let ctx = Av2FrameContext {
            header: frame.header(),
            references: None,
            first_picture_in_tu: true,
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
        let code = report
            .tree
            .find_by_path("frame_header_info.parameters.primary_ref_frame");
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
        assert!(tu.frames()[0].info().missing_reference_history());
        assert!(tu.frames()[0].info().header_bits().is_none());
    }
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
    assert!(good.frames()[0].info().quantization.is_some());

    let mut b = Av2TemporalAssembler::default();
    let hidden = picture(Kind::RegularTileGroup, 0, Av2Output::NotOutput, None);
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
    for bits in [0xa0, 0x90] {
        // Truncated segment table and truncated quantizer matrices.
        let partial =
            Av2Obu::try_new(header, Bytes::from(vec![0xe6, 0, 0x10, bits, 0xff])).unwrap();
        let error = assemble(&mut a, vec![td(), seq(), partial]).unwrap_err();
        assert!(matches!(error, Av2CodecError::FrameHeader { .. }));
    }
    let gray = Av2ObuStream::decode_exact(&include_bytes!("data/gray.obu")[..]).unwrap();
    let unit = assemble(&mut a, gray.obus).unwrap();
    assert!(unit.is_closed_random_access());
    assert_eq!(unit.frames()[0].info().tile_groups[0].tiles[0].data, 6..11);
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
        Bytes::from_static(&[0, 3, 0x41, 1, 0x80]),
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
fn a_new_clk_retires_only_the_external_sequence_it_replaced() {
    let mut parser = Av2TemporalAssembler::default();
    let dependent = mfh(64, 48);
    let inactive = with_sequence_id(1);
    let other_layer = in_extended_layer(seq(), 1);
    let ext = [
        seq(),
        dependent.clone(),
        inactive.clone(),
        seq(),
        other_layer.clone(),
    ];
    parser.install_external_parameters(9000, &ext).unwrap();
    let changed = new_layout(0xb1);
    let key = tiled_key(2, 0, 1, None);
    let via_mfh = picture(Kind::ClosedLoopKey, 1, Av2Output::Immediate, None);
    let conflict = |mut a: Av2TemporalAssembler, obus: Vec<_>, at| {
        assert!(matches!(
            a.assemble_external_unit(500, obus),
            Err(Av2CodecError::Assembly { offset, problem: Problem::SequenceChange }) if offset == at
        ));
    };
    conflict(parser.clone(), vec![changed.clone(), key.clone()], 500);
    let first = parser
        .assemble_external_unit(100, vec![via_mfh.clone()])
        .unwrap();
    for (a, b) in [(changed.clone(), seq()), (seq(), changed.clone())] {
        conflict(
            parser.clone(),
            vec![a.clone(), b, key.clone()],
            500 + a.encoded_len(),
        );
    }

    // The old MFH is already unavailable within the prospective CVS, but
    // a failed unit cannot permanently retire either external definition.
    let mut retry = parser.clone();
    assert!(matches!(
        retry.assemble_external_unit(500, vec![changed.clone(), via_mfh.clone()]),
        Err(Av2CodecError::Assembly {
            problem: Problem::MissingMultiFrame(1),
            ..
        })
    ));
    let restored = retry
        .assemble_external_unit(800, vec![via_mfh.clone()])
        .unwrap();
    assert!(
        restored
            .config()
            .unwrap()
            .same_decoder_config(first.config().unwrap())
    );

    let next = parser
        .assemble_external_unit(500, vec![changed.clone(), changed.clone(), key])
        .unwrap();
    let active = next.config().unwrap();
    let other = 9000 + seq().encoded_len() + dependent.encoded_len();
    assert_eq!(active.sequence_offset(), 500 + changed.encoded_len());
    let other_x = other + inactive.encoded_len() + seq().encoded_len();
    assert!(
        active
            .external_parameters()
            .eq([(other, &inactive), (other_x, &other_layer)])
    );
    assert_eq!(first.config().unwrap().external_parameters().len(), 4);
    let retained = [other, other_x, active.sequence_offset()];
    assert!(
        parser
            .parameter_offsets()
            .all(|pos| retained.contains(&pos))
    );
    for (frame, expected) in [
        (via_mfh, Problem::MissingMultiFrame(1)),
        (clk(), Problem::MissingSequence(0)),
    ] {
        assert!(matches!(
            parser.assemble_external_unit(1200, vec![frame]),
            Err(Av2CodecError::Assembly { problem, .. }) if problem == expected
        ));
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
fn only_resolved_parameter_obus_can_certify_a_random_access_point() {
    let content = Av2Obu::decode_exact(&[0x03, 0x60, 0x60, 0x34][..]).unwrap();
    assert!(content.content_interpretation().is_some());
    let unit = assemble(
        &mut Av2TemporalAssembler::default(),
        vec![td(), seq(), content, clk()],
    )
    .unwrap();
    assert!(unit.is_closed_random_access());
    for (kind, bytes) in [
        (Kind::OperatingPointSet, &[0x80, 0x40][..]),
        (Kind::BufferRemovalTiming, &[0x02][..]),
    ] {
        let parameter =
            Av2Obu::try_new(Av2ObuHeader::new(kind), Bytes::from_static(bytes)).unwrap();
        let mut records = vec![td(), seq(), clk()];
        records.insert(
            if kind == Kind::OperatingPointSet {
                1
            } else {
                2
            },
            parameter,
        );
        let unit = assemble(&mut Av2TemporalAssembler::default(), records).unwrap();
        assert_eq!(unit.random_access(), Av2RandomAccess::Closed, "{kind:?}");
        let binding = unit.frames()[0].removal_timings().first();
        if kind == Kind::BufferRemovalTiming {
            let binding = binding.unwrap();
            assert_eq!(binding.obu_index, 2);
            assert!(binding.operating_points.is_none());
        } else {
            assert!(binding.is_none());
        }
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
    let later = Av2Obu::decode_exact(&IVF[532..551]).unwrap();
    assert!(assemble(&mut a, vec![td(), later]).is_ok());
}

#[test]
fn layer_limits_apply_to_padding_only_after_sequence_activation() {
    for bytes in [[2, 0xe4, 0x20], [2, 0xe5, 0]] {
        let padding = Av2Obu::decode_exact(&bytes[..]).unwrap();
        let mut assembler = Av2TemporalAssembler::default();
        let error =
            assemble(&mut assembler, vec![td(), seq(), clk(), padding.clone()]).unwrap_err();
        assert_eq!(error.assembly_offset(), Some(242));
        assert!(matches!(
            error,
            Av2CodecError::Assembly {
                problem: Problem::LayerDependency,
                ..
            }
        ));
        assemble(&mut assembler, vec![td(), seq(), clk()]).unwrap();
        let error = assemble(&mut assembler, vec![td(), padding, regular()]).unwrap_err();
        assert_eq!(error.assembly_offset(), Some(2));
    }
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
    // Switching MFH selections cannot hide a changed external metadata list.
    let previous = unit.config().unwrap();
    let key = picture(Kind::ClosedLoopKey, 1, Av2Output::Immediate, None);
    for (headers, compatible) in [(vec![short.clone(), seq()], true), (vec![seq()], false)] {
        a.install_external_parameters(0, &headers).unwrap();
        let next = a
            .assemble_external_unit(200, vec![mfh(64, 48), key.clone()])
            .unwrap();
        assert_eq!(
            previous.is_inband_mfh_update(next.config().unwrap()),
            compatible
        );
    }
    a.install_external_parameters(10, &[short.clone(), group, seq(), mfh(64, 48)])
        .unwrap();
    let unit = a.assemble_external_unit(200, vec![key]).unwrap();
    assert_eq!(unit.config().unwrap().sequence_offset(), 24);
    assert_eq!(unit.config().unwrap().multi_frame_offset(), Some(46));
    assert!(unit.is_closed_random_access());
    let suffix = Av2Obu::decode_exact(&[5, 0xa0, 0x1f, 0x88, 1, 0x80][..]).unwrap();
    let content = Av2Obu::decode_exact(&[7, 0xa0, 0x1f, 0, 3, 0x41, 1, 0x80][..]).unwrap();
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

#[test]
fn cold_open_entry_checks_the_first_regular_output_against_the_open_key() {
    let mut a = Av2TemporalAssembler::default();
    a.assemble_external_unit(300, vec![seq(), access::open_key_at(4)])
        .unwrap();
    assert!(matches!(
        a.assemble_external_unit(
            600,
            vec![picture_at(
                Kind::RegularTileGroup,
                0,
                Av2Output::Immediate,
                None,
                4,
                5
            )]
        ),
        Err(Av2CodecError::Assembly {
            offset: 600,
            problem: Problem::OutputOrder { mlayer: 0, hint: 4 }
        })
    ));
}
