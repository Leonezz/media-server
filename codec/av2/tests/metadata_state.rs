//! AV2 §§6.16 and 7.3. The three picture instructions are the original
//! SVT-AV2 sequence, implicit picture and immediate output in display order
//! 0, 2, 1. Metadata bytes are independent of the production parser.
use bytes::Bytes;
use codec_av2::{
    assembly::{
        Av2AssemblyError, Av2CodedFrame, Av2OutputOrder, Av2PresentationAnchors, Av2RandomAccess,
        Av2TemporalAssembler,
    },
    errors::Av2CodecError,
    metadata::{Av2MetadataPayload as Payload, Av2MetadataType as Type},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuStream, Av2ObuType as Kind, GLOBAL_XLAYER_ID},
};
use std::num::NonZeroU32;
use wire_codec::{BitWrite, MsbBitWriter, WireDecode, WireEncode};

const IVF: &[u8] = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
const COLOR: &[u8] = &[3, 0x60, 0x60, 0x34];
const CLOCK: &[u8] = &[0x0b, 0x60, 4, 0, 0, 3, 0xe9, 0, 0, 0x75, 0x30, 0xa4];

fn obu(raw: &[u8]) -> Av2Obu {
    Av2Obu::decode_exact(raw).unwrap()
}

fn seq() -> Av2Obu {
    obu(&IVF[46..68])
}
fn key() -> Av2Obu {
    obu(&IVF[68..286])
}
fn hidden() -> Av2Obu {
    obu(&IVF[300..530])
}
fn shown() -> Av2Obu {
    obu(&IVF[532..551])
}

fn layer(obu: Av2Obu, m: u8, x: u8) -> Av2Obu {
    let h = Av2ObuHeader::try_new(obu.header().obu_type, 0, Some((m, x))).unwrap();
    Av2Obu::try_new(h, obu.payload().clone()).unwrap()
}

fn metadata(payload: &[u8]) -> Av2Obu {
    Av2Obu::try_new(
        Av2ObuHeader::new(Kind::MetadataShort),
        Bytes::copy_from_slice(payload),
    )
    .unwrap()
}

fn group(payload: &[u8]) -> Av2Obu {
    Av2Obu::try_new(
        Av2ObuHeader::new(Kind::MetadataGroup),
        Bytes::copy_from_slice(payload),
    )
    .unwrap()
}

fn registered(flags: u8, value: u8) -> Av2Obu {
    metadata(&[flags, 3, 0x41, value, 0x80])
}

fn cll(flags: u8, value: u8) -> Av2Obu {
    metadata(&[flags, 1, 0x03, value, 0, 10, 0x80])
}

fn assembler() -> Av2TemporalAssembler {
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(46, &[seq()]).unwrap();
    a
}

fn bodies(frame: &Av2CodedFrame) -> Vec<u8> {
    frame
        .metadata()
        .iter()
        .map(|m| {
            let range = m.unit().payload.as_ref().unwrap();
            m.obu().payload()[range.end as usize - 1]
        })
        .collect()
}

#[test]
fn prefix_suffix_and_group_cancellations_preserve_real_sources() {
    // Two registered provider units. Basic value 1 and enhanced value 2.
    let prefix = group(&[
        0, 1, 3, 6, 2, 0x44, 0, 0x41, 1, 3, 6, 2, 0x4c, 0, 0x41, 2, 0x80,
    ]);
    let suffix = registered(0xa3, 3);
    let start = 100;
    let end = start + prefix.encoded_len() + key().encoded_len();
    let mut a = assembler();
    let u = a
        .assemble_external_unit(start, vec![prefix.clone(), key(), suffix.clone()])
        .unwrap();
    assert!(u.is_closed_random_access());
    let first = &u.frames()[0];
    assert_eq!(bodies(first), [1, 2, 3]);
    let [one, two, three] = first.metadata_updates() else {
        panic!()
    };
    assert!(std::ptr::eq(one.obu(), two.obu()));
    assert_eq!(one.unit_index(), 0);
    assert_eq!(two.unit_index(), 1);
    assert_eq!(one.payload_range(), Some(109..111));
    assert_eq!(two.payload_range(), Some(116..118));
    assert_eq!(three.offset(), end);
    assert_eq!(three.payload_range(), Some(end + 4..end + 6));
    assert_eq!(
        three.obu().encode_to_vec().unwrap(),
        suffix.encode_to_vec().unwrap()
    );
    assert!(a.parameter_offsets().any(|offset| offset == end));
    let next = a.assemble_external_unit(400, vec![hidden()]).unwrap();
    assert_eq!(bodies(&next.frames()[0]), [1, 2, 3]);
    assert!(next.frames()[0].metadata_updates().is_empty());
    let cancel = group(&[0x80, 0, 3, 1, 0x80]);
    let final_unit = a
        .assemble_external_unit(800, vec![shown(), cancel])
        .unwrap();
    let last = &final_unit.frames()[0];
    assert!(last.metadata().is_empty());
    let [removed] = last.metadata_updates() else {
        panic!()
    };
    assert!(removed.unit().is_cancelled());
    assert_eq!(removed.payload_range(), None);
    assert_eq!(removed.offset(), 800 + shown().encoded_len());
    assert!(!a.parameter_offsets().any(|offset| offset == end));
    assert_eq!(bodies(first), [1, 2, 3]);
    assert!(u.retained_heap_bytes() > next.retained_heap_bytes());
}

#[test]
fn global_survives_cancel_and_only_another_global_replaces_it() {
    let original = layer(registered(0x10, 5), 0, GLOBAL_XLAYER_ID);
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(1500, &[original.clone(), seq()])
        .unwrap();
    let first = a.assemble_external_unit(1500, vec![key()]).unwrap();
    let source = &first.frames()[0].metadata()[0];
    assert!(source.is_external());
    assert_eq!(source.offset(), 1500);
    assert_eq!(source.payload_range(), Some(1505..1507));
    let change = a
        .assemble_external_unit(2000, vec![registered(0x21, 6), hidden()])
        .unwrap();
    assert_eq!(bodies(&change.frames()[0]), [6]);
    let mut branch = a.clone();
    let restored = a
        .assemble_external_unit(3000, vec![metadata(&[0x28, 3, 0x80]), shown()])
        .unwrap();
    assert_eq!(bodies(&restored.frames()[0]), [5]);
    assert!(restored.frames()[0].metadata()[0].is_external());
    let replaced = branch
        .assemble_external_unit(
            3000,
            vec![registered(0x20, 7), shown(), metadata(&[0xa8, 3, 0x80])],
        )
        .unwrap();
    assert_eq!(bodies(&replaced.frames()[0]), [7]);
    assert!(!replaced.frames()[0].metadata()[0].is_external());
    let boundary = branch.assemble_external_unit(4000, vec![key()]).unwrap();
    assert_eq!(bodies(&boundary.frames()[0]), [5]);
    assert_eq!(source.obu(), &original);
}

#[test]
fn no_persistence_terminates_basic_and_never_reaches_the_next_picture() {
    let mut a = assembler();
    a.assemble_external_unit(50, vec![registered(0x21, 1), key()])
        .unwrap();
    let update = a
        .assemble_external_unit(500, vec![hidden(), registered(0xa2, 2)])
        .unwrap();
    assert_eq!(bodies(&update.frames()[0]), [2]);
    let next = a.assemble_external_unit(850, vec![shown()]).unwrap();
    assert!(next.frames()[0].metadata().is_empty());
}

#[test]
fn unknown_target_is_never_silently_promoted_to_a_global_declaration() {
    let mut a = assembler();
    let unresolved = registered(0, 1);
    let key = a
        .assemble_external_unit(600, vec![unresolved.clone(), key()])
        .unwrap();
    assert_eq!(key.random_access(), Av2RandomAccess::RequiresContext);
    assert!(key.frames()[0].metadata().is_empty());
    for bad in [
        unresolved,
        registered(0x20, 1),
        registered(0x90, 1),
        registered(0x17, 1),
    ] {
        let err = a
            .install_external_parameters(40, &[layer(bad, 0, GLOBAL_XLAYER_ID), seq()])
            .unwrap_err();
        assert_eq!(err.assembly_offset(), Some(40));
        assert!(matches!(
            err,
            Av2CodecError::Assembly {
                problem: Av2AssemblyError::UnsupportedExternalParameter(Kind::MetadataShort),
                ..
            }
        ));
    }
}

#[test]
fn hdr_declarations_are_checked_on_the_first_picture_even_after_a_cancel() {
    let mut a = assembler();
    let clk = a
        .assemble_external_unit(60, vec![key(), cll(0xa1, 0x80)])
        .unwrap();
    let mut changed = a.clone();
    let repeated = a
        .assemble_external_unit(400, vec![cll(0x21, 0x80), hidden()])
        .unwrap();
    assert_eq!(repeated.frames()[0].metadata()[0].offset(), 400);
    let clear = metadata(&[0x28, 1, 0x80]);
    changed
        .assemble_external_unit(400, vec![clear, hidden()])
        .unwrap();
    let err = changed
        .assemble_external_unit(800, vec![cll(0x21, 0x81), shown()])
        .unwrap_err();
    assert_eq!(err.assembly_offset(), Some(800));
    assert_eq!(
        clk.frames()[0].metadata()[0].offset(),
        60 + key().encoded_len()
    );
    assert!(!changed.parameter_offsets().any(|p| p == 800));
    let new = changed.assemble_external_unit(900, vec![key()]).unwrap();
    assert!(new.frames()[0].metadata().is_empty());
    let late = changed
        .assemble_external_unit(1300, vec![cll(0x21, 0x80), hidden()])
        .unwrap_err();
    assert_eq!(late.assembly_offset(), Some(1300));
}

fn timecode(seconds: Option<u8>, n_frames: u16) -> Av2Obu {
    clock_stamp(seconds, n_frames, false)
}

fn clock_stamp(seconds: Option<u8>, n_frames: u16, discontinuity: bool) -> Av2Obu {
    let mut b = MsbBitWriter::new();
    b.write_bits(5, 0).unwrap(); // no drops or offsets
    b.write_bit(seconds.is_some());
    b.write_bit(discontinuity);
    b.write_bit(false);
    b.write_bits(9, u64::from(n_frames)).unwrap();
    if let Some(s) = seconds {
        b.write_bits(6, u64::from(s)).unwrap();
        b.write_bits(6, 15).unwrap();
        b.write_bits(5, 1).unwrap();
    } else {
        b.write_bit(false);
    }
    b.write_bits(5, 0).unwrap();
    b.byte_align_zero();
    metadata(&[&[0x22, 4][..], &b.into_bytes(), &[0x80]].concat())
}

#[test]
fn timecode_inherits_fields_in_decoding_order_but_checks_implicit_output_order() {
    let mut a = assembler();
    let first = a
        .assemble_external_unit(100, vec![obu(CLOCK), timecode(Some(20), 0), key()])
        .unwrap();
    let initial = &first.frames()[0];
    let origin = 100 + CLOCK.len();
    assert_eq!(initial.timecode().unwrap().hours_value, 1);
    assert!(matches!(
        initial.metadata()[0].unit().syntax(),
        Some(Payload::Timecode(_))
    ));
    assert_eq!(initial.metadata()[0].unit().metadata_type, Type::Timecode);
    let second = a
        .assemble_external_unit(500, vec![timecode(None, 2), hidden()])
        .unwrap();
    let earlier = second.frames()[0].timecode().unwrap();
    assert_eq!(earlier.seconds_value, 20);
    assert!(
        second.frames()[0]
            .timecode_sources()
            .unwrap()
            .iter()
            .all(|s| s.offset() == origin)
    );
    let mut bad = a.clone();
    let third = a
        .assemble_external_unit(900, vec![timecode(None, 1), shown()])
        .unwrap();
    let current = third.frames()[0].timecode().unwrap();
    assert!(current.clock_timestamp < earlier.clock_timestamp);
    assert_eq!(third.frames()[0].metadata()[0].offset(), 900);
    let err = bad
        .assemble_external_unit(900, vec![timecode(None, 3), shown()])
        .unwrap_err();
    assert_eq!(err.assembly_offset(), Some(500));
    let err = a
        .assemble_external_unit(1000, vec![timecode(None, 1), key()])
        .unwrap_err();
    assert_eq!(err.assembly_offset(), Some(1000));
}

fn assert_clock_regression(error: Av2CodecError, offset: usize) {
    assert_eq!(error.assembly_offset(), Some(offset));
    assert!(matches!(
        error,
        Av2CodecError::FrameHeader { source, .. }
            if matches!(*source, Av2CodecError::InvalidField { field: "clockTimestamp", .. })
    ));
}

#[test]
fn a_closed_key_validates_old_implicit_timecodes_before_replacing_the_clock() {
    let mut a = assembler();
    a.assemble_external_unit(100, vec![obu(CLOCK), timecode(Some(20), 0), key()])
        .unwrap();
    let pending = a
        .assemble_external_unit(500, vec![timecode(Some(19), 0), hidden()])
        .unwrap();
    let mut ordinary = a.clone();
    assert_clock_regression(
        ordinary
            .assemble_external_unit(900, vec![timecode(Some(20), 1), shown()])
            .unwrap_err(),
        500,
    );
    for restart in [vec![obu(CLOCK), timecode(Some(21), 0), key()], vec![key()]] {
        let mut branch = a.clone();
        let error = branch.assemble_external_unit(900, restart).unwrap_err();
        assert_clock_regression(error, 500);
        // The failed transition cannot publish a new assembly position.
        // The externally installed sequence is still available after the gap.
        let fresh = branch.assemble_external_unit(1300, vec![key()]).unwrap();
        assert!(!fresh.follows(&pending.position()));
    }
}

#[test]
fn complete_bitstream_checks_the_final_tu_before_releasing_its_timecodes() {
    let mut a = assembler();
    a.assemble_external_unit(100, vec![obu(CLOCK), timecode(Some(20), 0), key()])
        .unwrap();
    let unit = |clock| {
        let mut a = a.clone();
        for (offset, obu) in [(498, obu(&IVF[44..46])), (500, clock), (540, hidden())] {
            assert!(a.push(offset, obu).unwrap().is_none());
        }
        a
    };
    let mut cut = unit(timecode(Some(19), 0));
    assert_clock_regression(cut.clone().finish_bitstream().unwrap_err(), 500);
    assert!(cut.finish().unwrap().is_some());
    // The final TU can already have been delivered at a trusted boundary.
    assert_clock_regression(cut.finish_bitstream().unwrap_err(), 500);
    let last = unit(timecode(Some(20), 2))
        .finish_bitstream()
        .unwrap()
        .unwrap();
    assert_eq!(last.frames().len(), 1);
    assert_eq!(last.frames()[0].timecode().unwrap().seconds_value, 20);
}

#[test]
fn a_stream_cut_discards_the_old_queue_but_a_real_delimiter_must_validate_it() {
    let mut a = assembler();
    let first = a
        .assemble_external_unit(100, vec![obu(CLOCK), timecode(Some(20), 0), key()])
        .unwrap();
    let pending = a
        .assemble_external_unit(500, vec![timecode(Some(19), 0), hidden()])
        .unwrap();
    let mut order = Av2OutputOrder::default();
    order.observe_unit(&first, |_| 1).unwrap();
    order.observe_unit(&pending, |_| 2).unwrap();
    // End of the available recording is not evidence of a sequence boundary.
    assert!(a.finish().unwrap().is_none());
    let mut cut = a.clone();
    cut.reset();
    let start = cut.assemble_external_unit(900, vec![seq(), key()]).unwrap();
    assert!(!start.follows(&pending.position()));

    let delimiter = || obu(&IVF[44..46]);
    assert!(a.push(900, delimiter()).unwrap().is_none());
    assert!(a.push(902, key()).unwrap().is_none());
    assert_clock_regression(a.push(1200, delimiter()).unwrap_err(), 500);
    assert!(a.push(1202, key()).unwrap().is_none());
    let recovered = a.finish().unwrap().unwrap();
    assert!(!recovered.follows(&pending.position()));
    assert!(
        order.observe_unit(&recovered, |_| 3).unwrap()[0]
            .before
            .is_empty()
    );
}

#[test]
fn a_discontinuous_pending_stamp_can_restart_the_old_output_clock() {
    let mut a = assembler();
    a.assemble_external_unit(100, vec![obu(CLOCK), timecode(Some(20), 0), key()])
        .unwrap();
    a.assemble_external_unit(500, vec![clock_stamp(Some(19), 0, true), hidden()])
        .unwrap();
    a.assemble_external_unit(900, vec![obu(CLOCK), timecode(Some(2), 0), key()])
        .unwrap();
}

#[test]
fn a_flush_compares_every_pending_stamp_in_display_order() {
    // The first pending picture (hint 2) is displayed after hint 1.
    // Both are individually later than the key. Only comparing the last
    // stamp of hint 1 with the first stamp of hint 2 detects the regression.
    for last in [20, 21, 22] {
        let mut a = assembler();
        let mut order = Av2OutputOrder::default();
        let first = a
            .assemble_external_unit(100, vec![obu(CLOCK), timecode(Some(20), 0), key()])
            .unwrap();
        let later = a
            .assemble_external_unit(500, vec![timecode(Some(21), 0), hidden()])
            .unwrap();
        let earlier = a
            .assemble_external_unit(
                900,
                vec![
                    timecode(Some(20), 0),
                    timecode(Some(last), 0),
                    intra_with_output(Kind::RegularTileGroup, 1, 2, false),
                ],
            )
            .unwrap();
        for (unit, hint) in [(&first, 0), (&later, 2), (&earlier, 1)] {
            let batch = order.observe_unit(unit, |_| hint).unwrap();
            assert!(batch[0].before.is_empty() && batch[0].after.is_empty());
        }
        let next = a.assemble_external_unit(1200, vec![key()]);
        if last > 21 {
            assert_clock_regression(next.unwrap_err(), 500);
        } else {
            let batch = order.observe_unit(&next.unwrap(), |_| 3).unwrap();
            assert_eq!(batch[0].before, [1, 2]);
        }
    }
}

// Two independent extended layers. Changing the MSDO level at a CLK
// ends the CMVS. Repeating the original MSDO resets only the CLK layer.
fn operation(changed: bool) -> Av2Obu {
    let level = if changed { 0x2c } else { 0x24 };
    obu(&[8, 0x50, 4, level, 0x40, 0, 2, 0x42, 0x70])
}

fn two_streams() -> Av2TemporalAssembler {
    let mut a = Av2TemporalAssembler::default();
    a.assemble_external_unit(
        100,
        vec![
            operation(false),
            seq(),
            obu(CLOCK),
            timecode(Some(40), 0),
            key(),
            layer(seq(), 0, 1),
            layer(obu(CLOCK), 0, 1),
            layer(timecode(Some(20), 0), 0, 1),
            layer(key(), 0, 1),
        ],
    )
    .unwrap();
    a
}

#[test]
fn a_cmvs_end_checks_the_absent_stream_but_a_local_clk_waits() {
    let mut a = two_streams();
    let skipped = a
        .assemble_external_unit(
            1000,
            vec![layer(timecode(Some(19), 0), 0, 1), layer(hidden(), 0, 1)],
        )
        .unwrap();
    assert_eq!(skipped.frames()[0].timecode().unwrap().seconds_value, 19);
    let local = a
        .assemble_external_unit(1400, vec![operation(false), seq(), key()])
        .unwrap();
    assert!(!local.ends_previous_multistream());
    for restart in [
        vec![seq(), key()],
        vec![operation(true), seq(), key()],
        vec![operation(false), layer(seq(), 0, 1), layer(key(), 0, 1)],
    ] {
        let error = a.clone().assemble_external_unit(1800, restart).unwrap_err();
        assert_clock_regression(error, 1000);
    }
}

#[test]
fn a_new_clock_does_not_compare_across_layers_or_across_sequences() {
    let mut a = two_streams();
    // X1's 21 seconds is valid even though X0 has already output 40.
    a.assemble_external_unit(
        1000,
        vec![
            timecode(Some(41), 0),
            hidden(),
            layer(timecode(Some(21), 0), 0, 1),
            layer(hidden(), 0, 1),
        ],
    )
    .unwrap();
    let mut slower = CLOCK.to_vec();
    slower[7..11].copy_from_slice(&15_000u32.to_be_bytes());
    let end = a
        .assemble_external_unit(1800, vec![seq(), obu(&slower), timecode(Some(1), 0), key()])
        .unwrap();
    assert!(end.ends_previous_multistream());
    assert_eq!(
        end.frames()[0].timecode().unwrap().clock_timestamp,
        Some((3600 + 15 * 60 + 1) * 15_000)
    );
}

#[test]
fn equal_hints_in_one_stream_flush_timecodes_in_embedded_layer_order() {
    let mut a = Av2TemporalAssembler::default();
    a.assemble_external_unit(
        100,
        vec![
            layered_sequence(),
            obu(CLOCK),
            timecode(Some(20), 0),
            layered_key(0),
            layered_key(1),
        ],
    )
    .unwrap();
    let base = timecode(Some(22), 0);
    let lower = intra_with_output(Kind::RegularTileGroup, 5, 2, false);
    let second_offset = 500 + base.encoded_len() + lower.encoded_len();
    let upper = layer(intra_with_output(Kind::RegularTileGroup, 5, 3, false), 1, 0);
    let pending = a
        .assemble_external_unit(
            500,
            vec![base, lower, layer(timecode(Some(21), 0), 1, 0), upper],
        )
        .unwrap();
    assert_eq!(pending.frames().len(), 2);
    // Each timestamp would be valid against the earlier key on its own.
    assert_clock_regression(a.clone().finish_bitstream().unwrap_err(), second_offset);
    let error = a
        .assemble_external_unit(900, vec![seq(), key()])
        .unwrap_err();
    assert_clock_regression(error, second_offset);
}

#[test]
fn scan_type_requires_the_active_content_interpretation_and_frame_interval() {
    let mut a = assembler();
    let scan = |structure: u8| metadata(&[0x21, 8, structure << 3, 0x80]);
    let u = a
        .assemble_external_unit(100, vec![obu(COLOR), scan(0), key()])
        .unwrap();
    assert!(matches!(
        u.frames()[0].metadata()[0].unit().syntax(),
        Some(Payload::ScanType(_))
    ));
    let mut other = a.clone();
    let mode = other
        .assemble_external_unit(500, vec![scan(1), hidden()])
        .unwrap_err();
    assert_eq!(mode.assembly_offset(), Some(500));
    let interval = a
        .assemble_external_unit(500, vec![scan(7), hidden()])
        .unwrap_err();
    assert_eq!(interval.assembly_offset(), Some(500));
}

fn layered_sequence() -> Av2Obu {
    // M2 reaches M0 through M1. It has no direct M0 prediction dependency.
    obu(&[
        0x16, 4, 0x88, 0x0a, 1, 0x46, 0x6f, 0xf7, 0xd5, 0x7c, 0x41, 0xe2, 0xee, 0x69, 0x31, 0x8b,
        0x2b, 0x17, 0xef, 0x4d, 0xcd, 0x15, 0xa1,
    ])
}

fn layered_key(m: u8) -> Av2Obu {
    let slot = [3, 0x43, 0x83][usize::from(m)];
    layer(obu(&[8, 0x10, 0xe2, 8, slot, 0xe0, 0, 0, 0xb0]), m, 0)
}

#[test]
fn hdr_inherits_through_ci_but_metadata_masks_use_direct_dependencies() {
    let map = group(&[0, 0, 3, 8, 2, 0x64, 0, 7, 0x41, 1, 0x80]);
    let mut a = Av2TemporalAssembler::default();
    let u = a
        .assemble_external_unit(
            10,
            vec![
                layered_sequence(),
                obu(COLOR),
                cll(0x21, 0x80),
                map,
                layered_key(0),
                layered_key(1),
                layer(cll(0x21, 0x99), 2, 0),
                layered_key(2),
            ],
        )
        .unwrap();
    let [base, next, final_layer] = u.frames() else {
        panic!()
    };
    assert_eq!(base.metadata().len(), 2);
    assert_eq!(next.metadata().len(), 2);
    assert!(!base.metadata()[0].is_inherited());
    assert!(next.metadata()[0].is_inherited());
    assert_eq!(base.metadata()[0].offset(), next.metadata()[0].offset());
    assert!(!next.metadata()[1].is_inherited());
    assert_eq!(final_layer.metadata().len(), 1);
    assert!(!final_layer.metadata()[0].is_inherited());
    assert_eq!(final_layer.metadata()[0].offset(), u.obus()[6].offset);
}

#[test]
fn an_external_one_picture_value_expires_even_without_any_in_band_metadata() {
    let mut a = Av2TemporalAssembler::default();
    let once = layer(registered(0x12, 7), 0, GLOBAL_XLAYER_ID);
    a.install_external_parameters(10, &[once, layered_sequence()])
        .unwrap();
    let first = a.assemble_external_unit(50, vec![layered_key(1)]).unwrap();
    assert_eq!(bodies(&first.frames()[0]), [7]);
    let later = a
        .assemble_external_unit(200, vec![intra(Kind::RegularTileGroup, 5)])
        .unwrap();
    assert!(later.frames()[0].metadata().is_empty());
}

#[test]
fn global_targeting_does_not_imply_explicit_cross_layer_persistence() {
    let explicit = group(&[0, 0, 3, 8, 2, 0x64, 0, 3, 0x41, 7, 0x80]);
    for (record, persistent) in [(registered(0x11, 7), false), (explicit, true)] {
        let mut a = Av2TemporalAssembler::default();
        let start = a
            .assemble_external_unit(
                10,
                vec![layered_sequence(), record, layered_key(0), layered_key(1)],
            )
            .unwrap();
        assert_eq!(bodies(&start.frames()[0]), [7]);
        assert_eq!(bodies(&start.frames()[1]), [7]);
        let next = a
            .assemble_external_unit(200, vec![layer(intra(Kind::RegularTileGroup, 5), 1, 0)])
            .unwrap();
        assert_eq!(!next.frames()[0].metadata().is_empty(), persistent);
    }
}

#[test]
fn sparse_xlayer_maps_and_skipped_layers_preserve_their_own_state() {
    let mut a = Av2TemporalAssembler::default();
    let first = a
        .assemble_external_unit(
            70,
            vec![seq(), key(), layer(seq(), 0, 2), layer(key(), 0, 2)],
        )
        .unwrap();
    assert!(first.frames().iter().all(|f| f.metadata().is_empty()));
    // X0 mask is empty. The second map byte belongs to X2, not X1.
    let targeted = layer(
        group(&[0, 0, 3, 18, 2, 0x64, 0, 0, 0, 0, 5, 0, 1, 0x41, 9, 0x80]),
        0,
        GLOBAL_XLAYER_ID,
    );
    let next = a
        .assemble_external_unit(800, vec![targeted, hidden()])
        .unwrap();
    assert!(next.frames()[0].metadata().is_empty());
    let final_unit = a
        .assemble_external_unit(1200, vec![shown(), layer(hidden(), 0, 2)])
        .unwrap();
    assert!(final_unit.frames()[0].metadata().is_empty());
    assert_eq!(bodies(&final_unit.frames()[1]), [9]);
    assert_eq!(final_unit.frames()[1].metadata()[0].offset(), 800);
}

fn open_key() -> Av2Obu {
    let mut b = MsbBitWriter::new();
    b.write_bits(3, 0b111).unwrap(); // first tile, no MFH, sequence 0
    b.write_bits(3, 1).unwrap(); // long-term ID plus 1
    b.write_bits(3, 0).unwrap(); // no dependencies
    b.write_bit(true); // implicit output
    b.write_bit(false);
    b.write_bits(7, 4).unwrap(); // order hint
    b.write_bits(6, 0).unwrap();
    b.write_bytes(&[0x7c, 0, 0, 0xb0]).unwrap();
    Av2Obu::try_new(Av2ObuHeader::new(Kind::OpenLoopKey), b.into_bytes()).unwrap()
}

fn intra(kind: Kind, hint: u8) -> Av2Obu {
    intra_with_output(kind, hint, 2, true)
}

fn intra_with_output(kind: Kind, hint: u8, slot: u8, immediate: bool) -> Av2Obu {
    let mut b = MsbBitWriter::new();
    b.write_bits(4, 0b1110).unwrap(); // first tile, sequence 0, intra
    b.write_bit(immediate);
    if !immediate {
        b.write_bit(true); // implicit output
    }
    b.write_bit(false); // inherited size
    b.write_bits(7, u64::from(hint)).unwrap();
    b.write_bit(true);
    b.write_bits(3, u64::from(slot)).unwrap();
    b.write_bits(3, 0).unwrap(); // screen, intra BC, disable CDF
    b.write_bits(8, 124).unwrap(); // quantizer
    b.write_bits(15, 0).unwrap(); // quantization and in-loop tools
    b.byte_align_zero();
    b.write_bits(4, 0b1011).unwrap();
    Av2Obu::try_new(Av2ObuHeader::new(kind), b.into_bytes()).unwrap()
}

#[test]
fn open_access_marks_prior_state_and_leading_updates_cannot_escape() {
    let mut a = assembler();
    a.assemble_external_unit(60, vec![registered(0x21, 1), key()])
        .unwrap();
    let mut branch = a.clone();
    let open = a.assemble_external_unit(300, vec![open_key()]).unwrap();
    assert_eq!(open.random_access(), Av2RandomAccess::RequiresContext);
    assert_eq!(bodies(&open.frames()[0]), [1]);
    let repeated = branch
        .assemble_external_unit(300, vec![registered(0x21, 1), open_key()])
        .unwrap();
    assert_eq!(repeated.random_access(), Av2RandomAccess::OpenOrSwitch);
    let leading = a
        .assemble_external_unit(
            400,
            vec![registered(0x21, 2), intra(Kind::LeadingTileGroup, 2)],
        )
        .unwrap();
    assert_eq!(bodies(&leading.frames()[0]), [2]);
    let regular = a
        .assemble_external_unit(500, vec![intra(Kind::RegularTileGroup, 5)])
        .unwrap();
    assert_eq!(bodies(&regular.frames()[0]), [1]);
    assert_eq!(regular.frames()[0].metadata()[0].offset(), 60);
    assert!(!a.parameter_offsets().any(|p| p == 400));
}

#[test]
fn an_open_start_cannot_revive_external_metadata_cancelled_in_an_earlier_unit() {
    let mut a = Av2TemporalAssembler::default();
    let external = layer(registered(0x11, 7), 0, GLOBAL_XLAYER_ID);
    let cancel = metadata(&[0x28, 3, 0x80]);
    a.install_external_parameters(10, &[external, seq()])
        .unwrap();
    let mut fresh = a.clone();
    let mut repeated = a.clone();
    let first = a
        .assemble_external_unit(50, vec![cancel.clone(), key()])
        .unwrap();
    assert!(first.frames()[0].metadata().is_empty());
    let sequential = a.assemble_external_unit(300, vec![open_key()]).unwrap();
    assert_eq!(sequential.random_access(), Av2RandomAccess::RequiresContext);
    assert!(sequential.frames()[0].metadata().is_empty());
    let cold = fresh.assemble_external_unit(300, vec![open_key()]).unwrap();
    assert_eq!(bodies(&cold.frames()[0]), [7]);
    repeated
        .assemble_external_unit(50, vec![cancel.clone(), key()])
        .unwrap();
    let safe = repeated
        .assemble_external_unit(300, vec![cancel, open_key()])
        .unwrap();
    assert_eq!(safe.random_access(), Av2RandomAccess::OpenOrSwitch);
    assert!(safe.frames()[0].metadata().is_empty());
}

#[test]
fn retained_groups_count_all_siblings_once_and_rollback_on_overflow() {
    // A sibling remaining live retains the whole group. Both groups fit
    // individually and exceed the aggregate descriptor limit by one.
    let large = |count: usize| {
        let minus_one = count - 1;
        let mut b = vec![0, 0x80 | (minus_one & 0x7f) as u8, (minus_one >> 7) as u8];
        b.extend([1, 1].repeat(minus_one)); // HDR CLL cancellations
        b.extend([3, 6, 2, 0x4c, 0, 0x41, 1, 0x80]); // enhanced registered value
        group(&b)
    };
    let mut a = assembler();
    let before = a
        .assemble_external_unit(60, vec![large(8192), key()])
        .unwrap();
    let mut exact = a.clone();
    let legal = exact
        .assemble_external_unit(20000, vec![large(8192), hidden()])
        .unwrap();
    assert_eq!(bodies(&legal.frames()[0]), [1, 1]);
    let overflow = a
        .assemble_external_unit(20000, vec![large(8193), hidden()])
        .unwrap_err();
    assert!(matches!(
        overflow,
        Av2CodecError::Assembly {
            problem: Av2AssemblyError::UnitLimit,
            ..
        }
    ));
    assert_eq!(overflow.assembly_offset(), Some(20000));
    assert_eq!(bodies(&before.frames()[0]), [1]);
    assert_eq!(a.parameter_offsets().collect::<Vec<_>>(), [46, 46]);
    let recovered = a.assemble_external_unit(50000, vec![key()]).unwrap();
    assert!(recovered.frames()[0].metadata().is_empty());
}

#[test]
fn a_self_contained_suffix_hash_does_not_require_prior_state() {
    for algorithm in [0, 0xf0] {
        let mut payload = vec![0xa2, 5, algorithm];
        payload.extend([0xff; 16]);
        payload.push(0x80);
        let mut a = assembler();
        let u = a
            .assemble_external_unit(60, vec![key(), metadata(&payload)])
            .unwrap();
        assert!(u.is_closed_random_access());
        let [source] = u.frames()[0].metadata() else {
            panic!()
        };
        assert!(matches!(
            source.unit().syntax(),
            Some(Payload::DecodedFrameHash(_))
        ));
        assert_eq!(source.offset(), 60 + key().encoded_len());
        let next = a.assemble_external_unit(500, vec![hidden()]).unwrap();
        assert!(next.frames()[0].metadata().is_empty());
    }
}

#[test]
fn temporal_dependencies_filter_prior_updates_and_preserve_lower_layers() {
    // SVT's sequence with max_tlayer_id=1 and the explicit §5.4.1
    // dependency row for T1. The two maps differ only at [1][0].
    let sequence = |base: bool| {
        obu(&[
            0x16,
            4,
            0x80,
            0x0a,
            4,
            0x19,
            0xbf,
            0xdf,
            0x55,
            if base { 0xc8 } else { 0x88 },
            0x3c,
            0x5d,
            0xcd,
            0x26,
            0x31,
            0x65,
            0x62,
            0xfd,
            0xe9,
            0xb9,
            0xa2,
            0xb4,
            0x20,
        ])
    };
    let enhancement = |obu: Av2Obu| {
        let header = Av2ObuHeader::try_new(obu.header().obu_type, 1, None).unwrap();
        Av2Obu::try_new(header, obu.payload().clone()).unwrap()
    };
    for base in [true, false] {
        let mut a = Av2TemporalAssembler::default();
        a.assemble_external_unit(0, vec![sequence(base), registered(0x21, 1), key()])
            .unwrap();
        let next = a
            .assemble_external_unit(400, vec![enhancement(intra(Kind::RegularTileGroup, 1))])
            .unwrap();
        assert_eq!(
            bodies(&next.frames()[0]),
            if base { vec![1] } else { vec![] }
        );
        for flags in [0x21, 0x22] {
            let mut branch = a.clone();
            let changed = branch
                .assemble_external_unit(
                    500,
                    vec![
                        enhancement(registered(flags, 2)),
                        enhancement(intra(Kind::RegularTileGroup, 2)),
                    ],
                )
                .unwrap();
            assert_eq!(bodies(&changed.frames()[0]), [2]);
            let restored = branch
                .assemble_external_unit(600, vec![intra(Kind::RegularTileGroup, 3)])
                .unwrap();
            assert_eq!(bodies(&restored.frames()[0]), [1]);
        }
    }
}

#[test]
fn cold_open_entry_checks_its_queued_timecode_at_end_of_stream() {
    let mut a = assembler();
    a.assemble_external_unit(100, vec![obu(CLOCK), timecode(Some(20), 0), open_key()])
        .unwrap();
    a.assemble_external_unit(
        500,
        vec![
            timecode(Some(19), 0),
            intra_with_output(Kind::RegularTileGroup, 5, 2, false),
        ],
    )
    .unwrap();
    assert_clock_regression(a.finish_bitstream().unwrap_err(), 500);
}

fn point(ticks: u8) -> Av2Obu {
    metadata(&[0x22, 9, ticks, 0x80])
}

fn points(frame: &Av2CodedFrame) -> Vec<(usize, u32)> {
    frame
        .temporal_points()
        .map(|(source, point)| (source.offset(), point.frame_presentation_time))
        .collect()
}

#[test]
fn temporal_points_belong_to_display_instructions_even_on_the_same_picture() {
    let mut a = assembler();
    let clock = obu(&[0x0b, 0x60, 4, 0, 0, 0, 1, 0, 0, 0, 50, 0x20]);
    let first = a
        .assemble_external_unit(
            100,
            vec![clock, metadata(&[0x21, 9, 9, 0x80]), point(0), key()],
        )
        .unwrap();
    let implicit = a
        .assemble_external_unit(500, vec![point(4), hidden()])
        .unwrap();
    let repeat = a
        .assemble_external_unit(900, vec![point(2), obu(&[3, 0x30, 0xc8, 0x0c])])
        .unwrap();
    assert_eq!(first.frames()[0].metadata_updates().len(), 2);
    let mut history = Av2PresentationAnchors::default();
    let mut order = Av2OutputOrder::default();
    for (unit, at, expected, source) in [
        (&first, 0, None, 118),
        (&implicit, 4, Some(0), 500),
        (&repeat, 2, Some(0), 900),
    ] {
        let (next, mut displays) = history.advance(unit, 0, at).unwrap();
        let (frame, anchor) = displays.next().unwrap();
        assert!(displays.next().is_none());
        assert_eq!(anchor, expected);
        assert_eq!(points(frame), [(source, at)]);
        let ci = frame.display_timing().unwrap();
        assert_eq!(
            (ci.num_units_in_display_tick.get(), ci.time_scale.get()),
            (1, 50)
        );
        assert_eq!(ci.num_ticks_per_picture_minus_1, None);
        let released = order.observe_unit(unit, |_| at).unwrap();
        assert!(released[0].before.is_empty());
        assert_eq!(released[0].after, if at == 2 { &[4][..] } else { &[] });
        history = next;
    }
    assert!(order.finish().is_empty());
}

#[test]
fn matching_temporal_points_require_an_exact_interval_and_display_clock() {
    let mut a = assembler();
    // 1001/30000 s per tick. Both enhanced-persistence declarations
    // apply to the key. Report the physical unit that disagrees.
    let unit = a
        .assemble_external_unit(
            100,
            vec![
                obu(CLOCK),
                metadata(&[0x21, 9, 2, 0x80]),
                metadata(&[0x23, 9, 3, 0x80]),
                key(),
            ],
        )
        .unwrap();
    let frame = &unit.frames()[0];
    assert_eq!(points(frame), [(112, 2), (118, 3)]);
    let conflict = |ticks| {
        frame
            .temporal_point_conflict(ticks, NonZeroU32::MIN, NonZeroU32::new(90_000).unwrap())
            .map(|source| source.offset())
    };
    assert_eq!(conflict(Some(6006)), Some(118));
    assert_eq!(conflict(Some(6005)), Some(112));
    assert_eq!(conflict(None), Some(112));
    assert_eq!(conflict(Some(u128::MAX)), Some(112));

    let mut a = assembler();
    let unit = a
        .assemble_external_unit(0, vec![obu(CLOCK), point(1), key()])
        .unwrap();
    let check = |tick_num, tick_den| {
        unit.frames()[0].temporal_point_conflict(
            Some(1),
            NonZeroU32::new(tick_num).unwrap(),
            NonZeroU32::new(tick_den).unwrap(),
        )
    };
    assert!(check(1001, 30_000).is_none());
    // Both project to 33_366_666 ns when truncated.
    assert!(check(33_366_666, 1_000_000_000).is_some());
}

#[test]
fn temporal_points_filter_cancelled_hidden_and_discarded_metadata() {
    let mut a = assembler();
    let first = a
        .assemble_external_unit(
            100,
            vec![
                metadata(&[0x21, 9, 2, 0x80]),
                metadata(&[0x23, 9, 3, 0x80]),
                key(),
            ],
        )
        .unwrap();
    assert_eq!(points(&first.frames()[0]), [(100, 2), (106, 3)]);
    assert!(first.frames()[0].display_timing().is_none());
    assert!(
        first.frames()[0]
            .temporal_point_conflict(Some(2), NonZeroU32::MIN, NonZeroU32::MIN)
            .is_some()
    );
    let cancelled = a
        .assemble_external_unit(500, vec![metadata(&[0x28, 9, 0x80]), hidden()])
        .unwrap();
    assert!(points(&cancelled.frames()[0]).is_empty());
    assert!(
        cancelled.frames()[0]
            .temporal_point_conflict(None, NonZeroU32::MIN, NonZeroU32::MIN)
            .is_none()
    );
    let suffix = metadata(&[0xa2, 9, 0xff, 0xff, 0xff, 0xff, 0x0f, 0x80]);
    let end = a
        .assemble_external_unit(900, vec![shown(), suffix])
        .unwrap();
    assert_eq!(
        points(&end.frames()[0]),
        [(900 + shown().encoded_len(), u32::MAX)]
    );

    let raw = include_bytes!("data/avm-order-projection.obu");
    let unit = Av2TemporalAssembler::default()
        .assemble_external_unit(
            0,
            vec![
                obu(&raw[2..27]),
                point(3),
                obu(&raw[27..153]),
                obu(&raw[153..170]),
            ],
        )
        .unwrap();
    assert_eq!(unit.frames()[0].metadata().len(), 1);
    assert!(points(&unit.frames()[0]).is_empty());
    let (_, mut output) = Av2PresentationAnchors::default()
        .advance(&unit, 0, 0)
        .unwrap();
    assert!(std::ptr::eq(output.next().unwrap().0, &unit.frames()[1]));
    assert!(output.next().is_none());

    let mut a = assembler();
    let open = a.assemble_external_unit(100, vec![open_key()]).unwrap();
    let leading = a
        .assemble_external_unit(500, vec![point(2), intra(Kind::LeadingTileGroup, 2)])
        .unwrap();
    let (anchors, _) = Av2PresentationAnchors::default()
        .advance(&open, 0, 0)
        .unwrap();
    assert!(leading.frames()[0].is_discarded());
    assert!(points(&leading.frames()[0]).is_empty());
    assert!(anchors.advance(&leading, 0, 1).is_none());
}

#[test]
fn sparse_embedded_layers_have_independent_points_but_one_rap() {
    let data = include_bytes!("data/avm-mlayer-tip.obu");
    let mut headers = Av2ObuStream::decode_exact(&data[2..86]).unwrap().obus;
    headers.insert(3, obu(CLOCK));
    let mut a = Av2TemporalAssembler::default();
    let initial = a.assemble_external_unit(100, headers).unwrap();
    assert!(
        initial.frames()[0]
            .display_timing()
            .unwrap()
            .num_ticks_per_picture_minus_1
            .is_some()
    );
    let (anchors, frames) = Av2PresentationAnchors::default()
        .advance(&initial, 0, 33)
        .unwrap();
    assert_eq!(frames.map(|(_, at)| at).collect::<Vec<_>>(), [None, None]);
    for layers in [
        [Some(2), None],
        [None, Some(3)],
        [Some(2), Some(2)],
        [Some(2), Some(3)],
    ] {
        let mut obus = Vec::new();
        for (m, frame) in [obu(&data[88..100]), obu(&data[100..113])]
            .into_iter()
            .enumerate()
        {
            if let Some(ticks) = layers[m] {
                obus.push(layer(point(ticks), m as u8, 0));
            }
            obus.push(frame);
        }
        let unit = a.clone().assemble_external_unit(500, obus).unwrap();
        let (_, frames) = anchors.advance(&unit, 0, 80).unwrap();
        let mut points_per_layer = Vec::new();
        for (frame, reference) in frames {
            assert_eq!(reference, Some(33));
            assert_eq!(frame.display_timing(), initial.frames()[0].display_timing());
            points_per_layer.push(
                frame
                    .temporal_points()
                    .next()
                    .map(|(_, p)| p.frame_presentation_time as u8),
            );
        }
        assert_eq!(points_per_layer, layers);
        let mismatch = unit.coincident_temporal_point_conflict();
        assert_eq!(mismatch.is_some(), layers == [Some(2), Some(3)]);
        if let Some(source) = mismatch {
            assert_eq!(source.offset(), points(&unit.frames()[1])[0].0);
        }
    }
}

#[path = "support/local_ras.rs"]
pub mod local_ras;

#[test]
fn prior_rap_applies_to_open_leading_and_ras_but_an_ordinary_switch_is_not_a_rap() {
    let references = |raw: &[u8]| {
        let mut a = Av2TemporalAssembler::default();
        let mut offset = 0;
        let mut units = Vec::new();
        for obu in Av2ObuStream::decode_exact(raw).unwrap().obus {
            let size = obu.encoded_len();
            units.extend(a.push(offset, obu).unwrap());
            offset += size;
        }
        units.extend(a.finish_bitstream().unwrap());
        let mut anchors = Av2PresentationAnchors::default();
        let mut ids = Vec::new();
        for (index, unit) in units.iter().enumerate() {
            let (next, frames) = anchors.advance(unit, 0, index).unwrap();
            ids.extend(frames.map(|(_, id)| id));
            anchors = next;
        }
        ids
    };
    assert_eq!(
        references(include_bytes!("data/avm-olk-warm.obu")),
        [None, Some(0), Some(0), Some(1)]
    );
    assert_eq!(
        references(include_bytes!("data/avm-ras-retained.obu")),
        [None, Some(0), Some(1)]
    );
    assert_eq!(
        references(include_bytes!("data/avm-switch-explicit.obu")),
        [None, Some(0), Some(0), Some(0), Some(0), Some(0)]
    );
    // A regular M0 presentation precedes the only RAS (M7). Both refer
    // to TU 0. The next two-layer CLK sees the RAS as its predecessor.
    for implicit in [false, true] {
        let mut data = local_ras::lower_output_ras(implicit);
        data.extend_from_within(..local_ras::LAYERED_CUT);
        assert_eq!(
            references(&data),
            [None, None, Some(0), Some(0), Some(1), Some(1)]
        );
    }
}

#[test]
fn independent_extended_layers_need_not_count_from_the_same_rap() {
    let mut a = Av2TemporalAssembler::default();
    let unit = a
        .assemble_external_unit(
            10,
            vec![
                layer(seq(), 0, 1),
                layer(point(2), 0, 1),
                layer(key(), 0, 1),
                layer(seq(), 0, 2),
                layer(point(3), 0, 2),
                layer(key(), 0, 2),
            ],
        )
        .unwrap();
    assert_eq!(
        unit.frames()
            .iter()
            .flat_map(|f| f.temporal_points().map(|(_, p)| p.frame_presentation_time))
            .collect::<Vec<_>>(),
        [2, 3]
    );
    assert!(unit.coincident_temporal_point_conflict().is_none());
}

#[test]
fn another_streams_key_cannot_advance_the_display_anchor() {
    let mut a = Av2TemporalAssembler::default();
    let start = a
        .assemble_external_unit(10, vec![layer(seq(), 0, 1), layer(key(), 0, 1)])
        .unwrap();
    let (anchors, _) = Av2PresentationAnchors::default()
        .advance(&start, 1, 10)
        .unwrap();
    let data = include_bytes!("data/avm-x-closed.obu");
    let mut peer_key = key().encode_to_vec().unwrap();
    peer_key[4] = 2 << 1; // Match the X1 order hint in this TU (§7.3.7).
    let peer = a
        .assemble_external_unit(
            500,
            vec![
                obu(&data[114..123]),
                layer(hidden(), 0, 1),
                layer(seq(), 0, 2),
                layer(obu(&peer_key), 0, 2),
            ],
        )
        .unwrap();
    assert!(anchors.advance(&peer, 2, 20).is_none());
    assert!(anchors.advance(&peer, GLOBAL_XLAYER_ID, 20).is_none());
    let (next, mut frames) = anchors.advance(&peer, 1, 20).unwrap();
    assert_eq!(frames.next().unwrap().1, Some(10));
    assert!(frames.next().is_none());
    let after = a
        .assemble_external_unit(1100, vec![layer(shown(), 0, 1)])
        .unwrap();
    let (_, mut frames) = next.advance(&after, 1, 30).unwrap();
    assert_eq!(frames.next().unwrap().1, Some(10));
}

#[test]
fn an_absent_x_moves_with_the_first_msdo_even_without_a_presentation() {
    let mut a = Av2TemporalAssembler::default();
    let start = a
        .assemble_external_unit(10, vec![layer(seq(), 0, 1), layer(key(), 0, 1)])
        .unwrap();
    let (anchors, _) = Av2PresentationAnchors::default()
        .advance(&start, 1, 10)
        .unwrap();
    // §7.6: X1 initially stores its state under 1. The first MSDO assigns
    // X1 to stream 0 and X2 to stream 1. Only X2 has a picture in this TU.
    let msdo = obu(&include_bytes!("data/avm-x-closed.obu")[114..123]);
    let peer = a
        .assemble_external_unit(500, vec![msdo, layer(seq(), 0, 2), layer(key(), 0, 2)])
        .unwrap();
    let later = a
        .assemble_external_unit(1000, vec![layer(hidden(), 0, 2)])
        .unwrap();
    assert_eq!(later.frames()[0].stream_id(), 1);
    // Missing the first assignment must not transfer the anchor to X2.
    assert!(anchors.advance(&later, 2, 30).is_none());
    let (next, frames) = anchors.advance(&peer, 1, 20).unwrap();
    assert_eq!(frames.count(), 0);
    assert!(next.advance(&later, 2, 30).is_none());
    // A further label change maps stream 0 to X0.
    let shifted = a
        .assemble_external_unit(1500, vec![operation(false), seq(), key()])
        .unwrap();
    let (current, mut frames) = next.advance(&shifted, 0, 40).unwrap();
    assert_eq!(frames.next().unwrap().1, Some(10));
    let end = a
        .assemble_external_unit(1900, vec![operation(true), seq(), key()])
        .unwrap();
    assert!(end.ends_previous_multistream());
    assert!(current.advance(&end, 0, 50).is_none());
    let (_, mut fresh) = Av2PresentationAnchors::default()
        .advance(&end, 0, 50)
        .unwrap();
    assert_eq!(fresh.next().unwrap().1, None);
}
